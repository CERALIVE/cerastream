//! A test picture that draws nothing until it is picked.
//!
//! Its elements stay locked in NULL. [`Pattern::start`] runs them on one native worker and
//! hands out a [`Ticket`], which says when the picture can go on air: once the program's own
//! timeline has reached its first frame. The switch plays every input late by the session's
//! latency, so a cut made when that frame merely arrives would hold the last picture for
//! that long. A new run never inherits a queued picture, a probe or a late completion from
//! the previous one.
use super::{audio_mix::Fence, capture_rebind::close_off_air, launch_watch};
use super::{EngineError, SwitchMetrics};
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod cover;
mod launch;
pub(super) use cover::Covered;

const LIMIT: Duration = Duration::from_secs(2);
/// A program silent for this long, or since it began, has no cadence to keep.
const HELD_AFTER: Duration = Duration::from_millis(200);
/// Between two tries to close an input that still holds a frame.
const RETRY: Duration = Duration::from_millis(2);

pub(super) fn is_pattern(leg: &super::Leg) -> bool {
    !leg.is_capture && [super::LEG_A.0, super::LEG_B.0].contains(&leg.id.as_str())
}

pub(super) struct Pattern {
    pub id: &'static str,
    pad: gst::Pad,
    elements: Vec<gst::Element>,
    program: Arc<Mutex<SwitchMetrics>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    wanted: Option<Arc<Run>>,
    /// The native worker is changing the elements. It looks at `wanted` again before it ends.
    busy: bool,
    /// On air, so its errors are the program's.
    active: bool,
    waiters: usize,
}

struct Run {
    begun: Instant,
    progress: Mutex<Progress>,
}

#[derive(Default)]
struct Progress {
    started: bool,
    /// The running time of the first frame at the switch.
    first: Option<gst::ClockTime>,
    failed: bool,
}

/// One caller's interest in a run. The picture stops when the last one goes, unless it is
/// on air by then.
pub(super) struct Ticket {
    pattern: Arc<Pattern>,
    run: Arc<Run>,
    fence: Arc<Fence>,
}

impl Pattern {
    pub fn new(
        id: &'static str,
        pad: gst::Pad,
        elements: Vec<gst::Element>,
        program: Arc<Mutex<SwitchMetrics>>,
    ) -> Arc<Self> {
        let pattern = Arc::new(Self {
            id,
            pad,
            elements,
            program,
            state: Mutex::default(),
        });
        pattern.lock_elements(true);
        pattern
    }

    fn lock_elements(&self, locked: bool) {
        for element in &self.elements {
            element.set_locked_state(locked);
        }
    }

    pub fn contains(&self, object: &gst::Object) -> bool {
        self.elements
            .iter()
            .any(|e| e.upcast_ref::<gst::Object>() == object)
    }

    /// Whether an error of this picture ends here: it fails the switch that waits for it,
    /// never the program it is not part of.
    pub fn intercept_error(&self) -> bool {
        let state = self.state.lock();
        if state.active {
            return false;
        }
        if let Some(run) = &state.wanted {
            run.progress.lock().failed = true;
        }
        true
    }

    pub fn on_air(&self) -> bool {
        self.state.lock().active
    }

    /// Since when somebody waits for this picture.
    pub fn awaited_since(&self) -> Option<Instant> {
        let state = self.state.lock();
        let run = state.wanted.as_ref().filter(|_| !state.active);
        run.map(|run| run.begun)
    }

    pub fn start(self: &Arc<Self>, fence: Arc<Fence>) -> Ticket {
        let mut state = self.state.lock();
        let run = state
            .wanted
            .get_or_insert_with(|| {
                Arc::new(Run {
                    begun: Instant::now(),
                    progress: Mutex::default(),
                })
            })
            .clone();
        state.waiters += 1;
        if state.waiters == 1 {
            self.schedule(&mut state, &fence);
        }
        Ticket {
            pattern: self.clone(),
            run,
            fence,
        }
    }

    /// The program shows something else from now on.
    pub fn stop(self: &Arc<Self>, fence: &Arc<Fence>) {
        self.cancel(&mut self.state.lock(), fence);
    }

    /// A newer choice replaces the one that waits for this picture. One on air stays there
    /// until the program really moves.
    pub fn supersede(self: &Arc<Self>, fence: &Arc<Fence>) {
        let mut state = self.state.lock();
        if !state.active {
            self.cancel(&mut state, fence);
        }
    }

    fn cancel(self: &Arc<Self>, state: &mut State, fence: &Arc<Fence>) {
        if state.wanted.take().is_some() || state.active {
            state.waiters = 0;
            state.active = false;
            self.schedule(state, fence);
        }
    }

    fn schedule(self: &Arc<Self>, state: &mut State, fence: &Arc<Fence>) {
        if state.busy {
            return;
        }
        state.busy = true;
        let (pattern, fence) = (self.clone(), fence.clone());
        self.elements[0].call_async(move |_| pattern.drive(&fence));
    }

    /// Admitted like any native step of this graph: none begins once its teardown did, and
    /// that teardown waits for one under way. So no step may last as long as a frame does:
    /// only teardown can free one that a blocked output holds.
    fn drive(&self, fence: &Arc<Fence>) {
        loop {
            let Some(step) = fence.open() else {
                self.state.lock().busy = false;
                return;
            };
            // One that does not run has nothing to close, even if the switch points at it.
            let closed = self.is_closed() || {
                if !close_off_air(&self.pad) {
                    drop(step);
                    std::thread::sleep(RETRY);
                    continue;
                }
                self.close()
            };
            // Also after a start that was called off before the first element ran.
            self.lock_elements(closed);
            let run = {
                let mut state = self.state.lock();
                let Some(run) = state.wanted.clone() else {
                    state.busy = false;
                    return;
                };
                run
            };
            let started = closed && self.open(&run);
            let mut state = self.state.lock();
            if state.owns(&run) {
                state.busy = false;
                let mut progress = run.progress.lock();
                progress.started = started;
                progress.failed |= !started;
                return;
            }
        }
    }

    fn is_closed(&self) -> bool {
        let mut elements = self.elements.iter();
        elements.all(|element| element.current_state() == gst::State::Null)
    }

    /// A failed PAUSED transition can leave locked children in READY. They
    /// do not follow the parent back to NULL during a camera handoff.
    pub(super) fn after_null(&self) -> bool {
        self.is_closed() || self.close()
    }

    /// After its input of the switch: these would wait for a frame in there.
    fn close(&self) -> bool {
        let mut closed = true;
        for element in self.elements.iter().rev() {
            closed &= element.set_state(gst::State::Null).is_ok();
        }
        closed
    }

    fn open(&self, run: &Arc<Run>) -> bool {
        let observed = Arc::downgrade(run);
        let probe = self
            .pad
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let Some(run) = observed.upgrade() else {
                    return gst::PadProbeReturn::Remove;
                };
                let first = info.buffer().and_then(|b| launch_watch::timing(pad, b));
                let Some((time, _)) = first else {
                    return gst::PadProbeReturn::Drop;
                };
                run.progress.lock().first = Some(time);
                gst::PadProbeReturn::Remove
            });
        self.lock_elements(false);
        probe.is_some()
            && self.pad.set_active(true).is_ok()
            && self.elements.iter().rev().all(|element| {
                let wanted = self.state.lock().owns(run);
                wanted && element.sync_state_with_parent().is_ok()
            })
    }

    /// Whether the program can cut to a frame of this running time and keep its cadence.
    fn reached(&self, first: gst::ClockTime) -> bool {
        let program = self.program.lock();
        program.position.is_some_and(|at| at >= first)
            || program
                .last_buffer
                .is_none_or(|at| at.elapsed() > HELD_AFTER)
    }
}

impl State {
    fn owns(&self, run: &Arc<Run>) -> bool {
        self.wanted.as_ref().is_some_and(|r| Arc::ptr_eq(r, run))
    }
}

impl Ticket {
    pub fn picture(&self) -> &'static str {
        self.pattern.id
    }

    /// Whether the picture can go on air now; an error once it never will.
    pub fn check(&self) -> Result<bool, EngineError> {
        let late = self.run.begun.elapsed() >= LIMIT;
        let (first, failed) = {
            let state = self.pattern.state.lock();
            if !state.owns(&self.run) {
                return Err(EngineError::StartCancelled);
            }
            if state.active {
                return Ok(true);
            }
            let progress = self.run.progress.lock();
            (progress.first.filter(|_| progress.started), progress.failed)
        };
        match first {
            Some(first) if !failed => Ok(late || self.pattern.reached(first)),
            None if !failed && !late => Ok(false),
            _ => Err(EngineError::Internal(format!(
                "test picture {} failed to start",
                self.pattern.id
            ))),
        }
    }

    /// `poll` runs between two looks and can end the wait.
    pub async fn wait(
        &self,
        poll: impl Fn() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        while !self.check()? {
            poll()?;
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        Ok(())
    }

    pub fn commit(&self) {
        self.pattern.state.lock().active = true;
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.pattern.state.lock();
        if state.owns(&self.run) {
            state.waiters -= 1;
            if state.waiters == 0 && !state.active {
                self.pattern.cancel(&mut state, &self.fence);
            }
        }
    }
}
