//! The layout admission seam: compositor layout work on one exact graph,
//! admitted under `inner` and run outside it.
//!
//! The linearization point is a step's registration on the exact graph, taken
//! under `inner` in the section that reads the cut-in rule for the job's path.
//! Nothing new starts once an accepted Stop cuts in. A step registered before
//! that may still
//! enter its native call after `inner` is released: it finishes, and the Stop's
//! teardown, which waits for every registered step and for the job that owns it,
//! retires what it did. A driver that hangs can make that teardown wait.
use std::marker::PhantomData;
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use parking_lot::{Mutex, MutexGuard};

use super::{CompositionProperty, LayoutWriter};
use crate::engine::audio_mix::{Fence, Opening};
use crate::engine::authority::CutIn;
use crate::engine::config_change::ChangeClaim;
use crate::engine::{Engine, Inner};

/// A session's native work: the fence its teardown retires before anything
/// else, then waits on.
#[derive(Default)]
pub(in crate::engine) struct NativeOwner {
    steps: Arc<Fence>,
    pub(in crate::engine) inputs: crate::engine::output_size::measure::InputSlot,
}

impl NativeOwner {
    /// The fence, for an admission held outside any job: the Apply's READY trial.
    pub(in crate::engine) fn steps(&self) -> Arc<Fence> {
        Arc::clone(&self.steps)
    }

    /// Admit nothing more, then wait for every step already admitted.
    pub(in crate::engine) fn retire(&self, retained: bool) {
        self.steps.retire();
        self.steps.wait_opened(retained);
    }
}

/// The native operations a [`StepPermit`] admits, one type each.
pub(in crate::engine) mod op {
    pub(in crate::engine) struct Layout;
    /// A camera's capture spec, which may read its device (HDMI timings).
    pub(in crate::engine) struct Prepare;
    /// A camera's preflight probe to PLAYING.
    pub(in crate::engine) struct Probe;
    /// A camera leg's elements and pad entering the live graph.
    pub(in crate::engine) struct Attach;
    /// One camera element's start in the live graph.
    pub(in crate::engine) struct Activate;
}

/// Custody of one layout job on one exact graph. It exists only once this
/// engine's own `inner` guard checked the matched Stop, the live graph and the
/// graph's registration in one section, and the graph's teardown waits while
/// the job lives. It starts nothing itself: each native step takes a fresh
/// [`StepPermit`] for one operation.
pub(in crate::engine) struct JobCustody {
    graph: Graph,
    job: Arc<Job>,
}

/// One job's registration with its graph's teardown, and the claim of the
/// change it serves: the claim's fallback announcement waits for the job.
struct Job {
    _registration: Opening,
    _change: Option<Arc<ChangeClaim>>,
}

/// Permission for exactly one native operation `Op` of one job, admitted afresh
/// under `inner`. Not `Clone`; the operation consumes it. A permit admitted
/// before a Stop matched may still enter its operation once `inner` is
/// released, and that Stop's teardown waits for it; none is admitted after the
/// match.
pub(in crate::engine) struct StepPermit<Op> {
    _job: Arc<Job>,
    _step: Opening,
    op: PhantomData<Op>,
}

struct Graph {
    inner: Arc<Mutex<Inner>>,
    pipeline: gst::Pipeline,
    /// The session's fence, taken in the section that admitted the job; the
    /// pipeline check pins every later step to that same session.
    steps: Arc<Fence>,
    /// The path a Stop cuts into, fixed at admission for every step.
    path: CutIn,
}

impl Engine {
    /// Under this engine's own `inner` guard: custody of native work on
    /// `pipeline`'s graph, registered with `native`, that graph's native owner,
    /// on `path`: `Layout` for the layout seam, `Camera` for camera operations.
    /// The job keeps `change`'s claim alive. A guard of any other lock is
    /// refused.
    pub(in crate::engine) fn admit_native(
        &self,
        inner: &MutexGuard<'_, Inner>,
        pipeline: &gst::Pipeline,
        native: &NativeOwner,
        path: CutIn,
        change: Option<Arc<ChangeClaim>>,
    ) -> Result<JobCustody, EngineError> {
        JobCustody::register(
            inner,
            Graph {
                inner: Arc::clone(&self.inner),
                pipeline: pipeline.clone(),
                steps: native.steps(),
                path,
            },
            change,
        )
    }
}

impl Graph {
    /// Refused once an accepted Stop cuts into this job's path, once this graph
    /// is no longer the live one, or once its teardown retired it.
    fn register(&self, inner: &Inner) -> Result<Opening, EngineError> {
        live_session(inner, &self.pipeline, self.path)?;
        self.steps.open().ok_or(EngineError::StartCancelled)
    }

    fn permit<Op>(
        &self,
        job: &Arc<Job>,
        _step: &'static str,
    ) -> Result<StepPermit<Op>, EngineError> {
        #[cfg(test)]
        reach(&self.pipeline, _step, false);
        let step = self.register(&self.inner.lock())?;
        #[cfg(test)]
        reach(&self.pipeline, _step, true);
        Ok(StepPermit {
            _job: Arc::clone(job),
            _step: step,
            op: PhantomData,
        })
    }
}

fn live_session<'a>(
    inner: &'a Inner,
    pipeline: &gst::Pipeline,
    path: CutIn,
) -> Result<&'a crate::engine::Session, EngineError> {
    if inner.stop_cuts_in(path) {
        return Err(EngineError::StartCancelled);
    }
    inner
        .session
        .as_ref()
        .filter(|session| session.pipeline == *pipeline)
        .ok_or(EngineError::NotStreaming)
}

/// Admit one step for a staged edit, already registered with the graph owner.
pub(in crate::engine) fn admit_edit_step(
    inner: &Inner,
    pipeline: &gst::Pipeline,
    path: CutIn,
) -> Result<Opening, EngineError> {
    live_session(inner, pipeline, path)?
        .native
        .steps()
        .open()
        .ok_or(EngineError::StartCancelled)
}

impl JobCustody {
    fn register(
        guard: &MutexGuard<'_, Inner>,
        graph: Graph,
        change: Option<Arc<ChangeClaim>>,
    ) -> Result<Self, EngineError> {
        if !std::ptr::eq(MutexGuard::mutex(guard), Arc::as_ptr(&graph.inner)) {
            return Err(EngineError::Internal(
                "native admission outside this engine's state lock".into(),
            ));
        }
        let registration = graph.register(guard)?;
        Ok(Self {
            graph,
            job: Arc::new(Job {
                _registration: registration,
                _change: change,
            }),
        })
    }

    /// The next native step on this job's graph, for operation `Op`.
    pub(in crate::engine) fn next<Op>(
        &self,
        step: &'static str,
    ) -> Result<StepPermit<Op>, EngineError> {
        self.graph.permit(&self.job, step)
    }
}

impl StepPermit<op::Layout> {
    /// The compositor's layout properties, written outside `inner`: the setter
    /// can wait on the compositor's allocator.
    pub(in crate::engine) fn write(
        self,
        writer: &LayoutWriter,
        properties: &[CompositionProperty],
    ) -> Result<(), EngineError> {
        properties
            .iter()
            .try_for_each(|property| writer.write(*property))
    }

    /// Write `properties` back through the one shared write-back.
    pub(in crate::engine) fn undo(
        self,
        writer: &LayoutWriter,
        properties: &[CompositionProperty],
    ) -> Result<(), EngineError> {
        super::compensation::write_back(writer, properties)
    }
}

// Compile-time proof: neither custody nor a permit can be cloned, so each permit
// is spent by the one operation that consumes it. This stops compiling if either
// type ever gains `Clone` (the ambiguous-impl form of a negative trait assertion).
#[cfg(test)]
const _: () = {
    trait AmbiguousIfClone<A> {
        fn some_item() {}
    }
    impl<T> AmbiguousIfClone<()> for T {}
    impl<T: Clone> AmbiguousIfClone<u8> for T {}
    let _ = <JobCustody as AmbiguousIfClone<_>>::some_item;
    let _ = <StepPermit<op::Layout> as AmbiguousIfClone<_>>::some_item;
};

/// Test seam: hold a step on a graph, keyed by its pipeline, at its entry
/// (`false`) or once admitted (`true`), once.
#[cfg(test)]
pub(in crate::engine) static STEP_HELD: Mutex<
    Vec<(
        gst::Pipeline,
        &'static str,
        bool,
        crate::engine::internal_transition::RecoveryClearBarrier,
    )>,
> = Mutex::new(Vec::new());

#[cfg(test)]
pub(in crate::engine) fn reach(pipeline: &gst::Pipeline, step: &'static str, admitted: bool) {
    let held = {
        let mut held = STEP_HELD.lock();
        held.iter()
            .position(|(at, name, phase, _)| at == pipeline && *name == step && *phase == admitted)
            .map(|index| held.remove(index).3)
    };
    if let Some((entered, resume)) = held {
        let _ = entered.send(());
        let _ = resume.recv_timeout(super::SEAM_RESUME);
    }
}

#[cfg(test)]
#[path = "../tests/layout_admission.rs"]
mod tests;
