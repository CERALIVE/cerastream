use std::sync::Arc;
use std::time::Duration;

use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gstreamer as gst;
use parking_lot::Mutex;

use super::{op, JobCustody, NativeOwner, STEP_HELD};
use crate::engine::authority::CutIn;
use crate::engine::composition::{
    CompositionProperty, CompositionSession, LayoutWriter, WRITE_HELD, WRITE_PANIC, WRITE_REFUSED,
};
use crate::engine::start_attempt::LegacyStream;
use crate::engine::{Engine, Session};

/// Bounds a wait the test expects to end at once; never the reason a test passes.
const BOUND: Duration = Duration::from_secs(10);

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _config: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

/// A streaming legacy identity whose live session is a composition whose
/// compositor records its writes.
struct Live {
    engine: Engine,
    native: Arc<NativeOwner>,
    pipeline: gst::Pipeline,
    element: gst::Element,
    writes: Arc<Mutex<Vec<CompositionProperty>>>,
}

fn live() -> Live {
    gst::init().expect("GStreamer initializes");
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let element = gst::ElementFactory::make("identity")
        .build()
        .expect("identity element");
    let writes = Arc::new(Mutex::new(Vec::new()));
    let mut session = Session::fake(Arc::new(StubTransport));
    session.composition = Some(CompositionSession::fake(
        element.clone(),
        "primary".to_string(),
        CompositionConfig {
            rect: None,
            secondary_input_id: "secondary".to_string(),
            layout: CompositionLayout::PipTopRight,
            alpha: Some(0.65),
        },
        Arc::clone(&writes),
    ));
    let pipeline = session.pipeline.clone();
    {
        let mut inner = engine.inner.lock();
        inner.legacy_stream = Some(LegacyStream::new().expect("stream identity"));
        inner.session = Some(session);
    }
    Live {
        engine,
        native: Arc::new(NativeOwner::default()),
        pipeline,
        element,
        writes,
    }
}

impl Live {
    fn admit(&self) -> Result<JobCustody, EngineError> {
        self.admit_on(CutIn::Layout)
    }

    fn admit_on(&self, path: CutIn) -> Result<JobCustody, EngineError> {
        let inner = self.engine.inner.lock();
        self.engine
            .admit_native(&inner, &self.pipeline, &self.native, path, None)
    }

    fn writer(&self) -> LayoutWriter {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("live session");
        session.composition.as_ref().expect("composition").writer()
    }

    /// The ledger state an accepted Stop of `cause` leaves on the live identity:
    /// what every registration reads through the cut-in rule.
    fn accept_stop(inner: &crate::engine::Inner, cause: StopCause) {
        let record = Arc::clone(&inner.legacy_stream.as_ref().expect("live identity").record);
        let _held = inner.stop_ledger.accept(&record, cause);
        assert!(inner.stop_cuts_in(CutIn::Layout));
    }
}

/// Teardown waits for every registration on the graph: the job, each of its
/// steps and an admission outside any job (the Apply's READY trial). The count
/// is what a retained wait waits on; the wait ends once the last one drops.
#[test]
fn teardown_waits_for_every_registration_on_the_graph() {
    let live = live();
    let custody = live.admit().expect("job admitted");
    let step = custody
        .next::<op::Layout>("composition-layout")
        .expect("step admitted");
    let trial = live.native.steps().open().expect("trial admitted");
    assert_eq!(live.native.steps().openings(), 3);

    drop(step);

    assert_eq!(
        live.native.steps().openings(),
        2,
        "a finished step took another registration with it"
    );
    let owner = Arc::clone(&live.native);
    let (done, finished) = std::sync::mpsc::channel();
    let teardown = std::thread::spawn(move || {
        owner.retire(true);
        let _ = done.send(());
    });
    drop(custody);
    drop(trial);
    assert!(
        finished.recv_timeout(BOUND).is_ok(),
        "teardown kept waiting after the last registration dropped"
    );
    teardown.join().expect("teardown thread");
    assert!(matches!(live.admit(), Err(EngineError::StartCancelled)));
    assert!(live.native.steps().open().is_none());
}

/// The registration is the linearization point: a step admitted before an
/// accepted Stop cut into the layout still writes, and nothing is admitted
/// after it, whatever the Stop's cause (owner decision R2).
#[test]
fn nothing_is_admitted_once_an_accepted_stop_cuts_in() {
    for cause in [StopCause::Client, StopCause::Operator] {
        let live = live();
        let custody = live.admit().expect("job admitted");
        let before = custody
            .next::<op::Layout>("composition-layout")
            .expect("admitted before the Stop");

        Live::accept_stop(&live.engine.inner.lock(), cause);

        assert!(
            matches!(
                custody.next::<op::Layout>("composition-undo"),
                Err(EngineError::StartCancelled)
            ),
            "a step was admitted after a {cause:?} Stop cut into the layout"
        );
        assert!(matches!(live.admit(), Err(EngineError::StartCancelled)));
        before
            .write(&live.writer(), &[CompositionProperty::Alpha(0.5)])
            .expect("the step admitted before the Stop finishes");
        assert_eq!(*live.writes.lock(), [CompositionProperty::Alpha(0.5)]);
    }
}

/// Camera operations stay operator-only until the camera cut-in PR: a client
/// Stop leaves a camera job admitting steps, and an operator Stop refuses them.
/// The path is what is tested; camera operation kinds come with that PR.
#[test]
fn a_camera_operation_is_cut_by_an_operator_stop_alone() {
    let live = live();
    let custody = live.admit_on(CutIn::Camera).expect("camera job admitted");

    Live::accept_stop(&live.engine.inner.lock(), StopCause::Client);

    assert!(
        custody.next::<op::Layout>("camera-step").is_ok() && live.admit_on(CutIn::Camera).is_ok(),
        "a client Stop cut into a camera operation"
    );
    Live::accept_stop(&live.engine.inner.lock(), StopCause::Operator);
    assert!(
        matches!(
            custody.next::<op::Layout>("camera-step"),
            Err(EngineError::StartCancelled)
        ),
        "an operator Stop left a camera operation admitting steps"
    );
    assert!(matches!(
        live.admit_on(CutIn::Camera),
        Err(EngineError::StartCancelled)
    ));
}

/// A job is bound to this engine and to the graph it was admitted on: a guard
/// of another engine's lock admits nothing, and once the live session is a
/// different graph no step is admitted on the old one.
#[test]
fn a_job_is_bound_to_this_engine_and_its_live_graph() {
    let live = live();
    let other = Engine::new(Config::default(), HardwareKind::Rk3588);
    let foreign = live.engine.admit_native(
        &other.inner.lock(),
        &live.pipeline,
        &live.native,
        CutIn::Layout,
        None,
    );
    assert!(matches!(foreign, Err(EngineError::Internal(_))));
    let custody = live.admit().expect("job admitted");

    live.engine.inner.lock().session = Some(Session::fake(Arc::new(StubTransport)));

    assert!(
        matches!(
            custody.next::<op::Layout>("composition-layout"),
            Err(EngineError::NotStreaming)
        ),
        "a step was admitted on a graph that is no longer live"
    );
    assert!(matches!(live.admit(), Err(EngineError::NotStreaming)));
}

/// A step that reached its entry before the Stop but registers after it is
/// refused, while a step registered before the Stop runs its write after it:
/// the Stop's acceptance never waits for that in-flight write.
#[test]
fn a_step_registers_where_it_runs() {
    let live = live();
    let custody = Arc::new(live.admit().expect("job admitted"));
    let admitted = custody
        .next::<op::Layout>("composition-layout")
        .expect("admitted before the Stop");
    let (write_entered, write_parked) = tokio::sync::oneshot::channel();
    let (resume_write, write_resume) = std::sync::mpsc::channel();
    WRITE_HELD
        .lock()
        .push((live.element.clone(), (write_entered, write_resume)));
    let writer = live.writer();
    let writing =
        std::thread::spawn(move || admitted.write(&writer, &[CompositionProperty::Alpha(0.5)]));
    let (step_entered, step_parked) = tokio::sync::oneshot::channel();
    let (resume_step, step_resume) = std::sync::mpsc::channel();
    STEP_HELD.lock().push((
        live.pipeline.clone(),
        "composition-undo",
        false,
        (step_entered, step_resume),
    ));
    let asking = {
        let custody = Arc::clone(&custody);
        std::thread::spawn(move || custody.next::<op::Layout>("composition-undo").map(drop))
    };
    write_parked
        .blocking_recv()
        .expect("the write is in flight");
    step_parked
        .blocking_recv()
        .expect("the step reached its entry");

    let inner = live
        .engine
        .inner
        .try_lock_for(BOUND)
        .expect("the Stop waited for the in-flight layout write");
    Live::accept_stop(&inner, StopCause::Operator);
    drop(inner);
    resume_step.send(()).expect("resume the step");
    resume_write.send(()).expect("resume the write");

    assert!(
        matches!(
            asking.join().expect("asking thread"),
            Err(EngineError::StartCancelled)
        ),
        "a step registered after the Stop matched"
    );
    writing
        .join()
        .expect("writing thread")
        .expect("the admitted write finishes");
    assert_eq!(*live.writes.lock(), [CompositionProperty::Alpha(0.5)]);
}

/// Undo goes on past a refused or panicking setter and reports the first
/// refusal, so a half-restored layout is never reported as restored.
#[test]
fn undo_attempts_every_property_and_reports_the_first_refusal() {
    let live = live();
    let custody = live.admit().expect("job admitted");
    let undo = [
        CompositionProperty::Layout(CompositionLayout::PipTopRight),
        CompositionProperty::Alpha(0.65),
        CompositionProperty::Rect {
            pad: 1,
            xpos: Some(8),
            ypos: Some(8),
            width: Some(320),
            height: Some(180),
        },
    ];
    WRITE_REFUSED.lock().push((live.element.clone(), undo[0]));
    WRITE_PANIC.lock().push((live.element.clone(), 1));

    let restored = custody
        .next::<op::Layout>("composition-undo")
        .expect("fresh permit")
        .undo(&live.writer(), &undo);

    assert!(
        matches!(&restored, Err(EngineError::Internal(reason)) if reason == "injected compositor property refusal"),
        "{restored:?}"
    );
    assert_eq!(
        *live.writes.lock(),
        [undo[2]],
        "the undo stopped at a refusal or a panic"
    );
}
