//! The shared session/idle preview director extracted from the preview concern
//! (E5, no behavior change).
//!
//! Owns [`SharedPreviewLeg`] — the single-locked state machine bridging the
//! WebSocket server's [`LegControl`] to whichever preview source is live (the
//! program-encoder tap while streaming, a standalone idle capture pipeline while
//! idle) — plus the [`IdleBuildOutcome`] contract the publisher module fulfils.

use std::time::Duration;

use parking_lot::Mutex;

use cerastream_core::preview::{
    IdlePreviewPipeline, LegControl, PreviewActivation, PreviewLeg, PreviewSourceFailure,
};

/// Builds a fresh standalone idle-preview pipeline (Todo 58) for a specific applied
/// capture-device id — realized, publisher-attached, and PLAYING — or a typed
/// failure the director surfaces to the client. Set once in
/// `set_preview_publisher` (which is when the publisher becomes known).
pub(crate) type IdlePreviewBuilder = Box<dyn Fn(&str) -> IdleBuildOutcome + Send + Sync>;

/// The result of one idle-pipeline build attempt for a resolved applied device id.
pub(crate) enum IdleBuildOutcome {
    /// A realized, playing, publisher-attached pipeline for the applied device.
    Built(IdlePreviewPipeline),
    /// A typed failure (device gone / busy / build or PLAYING error) to surface to
    /// the connecting preview client.
    Failed(PreviewSourceFailure),
}

/// Why the capture-lease handoff to the program graph could not complete. The
/// idle-preview pipeline must reach NULL (release the device) before `build_session`
/// opens the same device; if the bounded join times out the engine fails the start
/// closed rather than racing into a probable V4L2 `EBUSY` (Todo 10 item 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureLeaseError {
    SuspendTimeout,
}

/// The bounded join the idle pipeline is given to reach NULL when a stream session
/// claims the capture device (Todo 10 item 6: bounded-NULL fail-closed).
const IDLE_SUSPEND_TIMEOUT: Duration = Duration::from_secs(3);

/// Directs preview frame production across the engine's two preview sources,
/// bridging the WebSocket server's [`LegControl`] to whichever is live:
///
///   * **Session mode** (a stream is running): frames come from the [`PreviewLeg`]
///     spliced off the program encoder. `set_active` toggles its valve — the
///     original zero-idle-cost behavior.
///   * **Idle mode** (no stream): frames come from a standalone
///     [`IdlePreviewPipeline`] built on demand off the same capture device
///     (Todo 58), so a preview client connecting while idle sees real video.
///
/// A capture device opens once, so the two sources never coexist: the engine
/// calls [`SharedPreviewLeg::enter_session`] before a stream opens the device
/// (tearing down the idle pipeline) and [`SharedPreviewLeg::leave_session`] after
/// it stops (re-arming the idle pipeline if a consumer still wants it). Every
/// method takes the one state lock, so `set_active` (WS thread) and the session
/// transitions (engine `lifecycle`) are fully serialized — the device handoff has
/// no race.
#[derive(Default)]
pub(crate) struct SharedPreviewLeg {
    state: Mutex<SharedPreviewLegState>,
}

#[derive(Default)]
struct SharedPreviewLegState {
    /// The program-tap leg (session mode); `None` while idle.
    leg: Option<PreviewLeg>,
    /// The standalone capture pipeline (idle mode); `None` while streaming.
    idle: Option<IdlePreviewPipeline>,
    /// The applied device id the current idle pipeline previews — used to detect a
    /// re-apply (a new source id) so the pipeline is rebuilt for the new device.
    idle_source: Option<String>,
    /// The last applied capture-device id (CeraUI's `start.input_id`). Drives which
    /// device idle preview opens; survives session transitions so a re-arm after a
    /// stream reuses it. `None` ⇒ no source applied yet.
    applied_source: Option<String>,
    /// At least one preview consumer wants frames. Survives across session
    /// transitions so preview resumes automatically on the other side.
    active: bool,
    /// A stream session currently holds the capture device.
    session_active: bool,
    /// A same-codec PASSTHROUGH stream is live: there is no encoder to tap, so
    /// streaming preview is unavailable and the server reports `passthrough-active`.
    passthrough_active: bool,
    /// The most recent idle activation failure, surfaced to a late-joining consumer.
    last_failure: Option<PreviewSourceFailure>,
    builder: Option<IdlePreviewBuilder>,
}

impl SharedPreviewLeg {
    /// Wire the idle-pipeline builder (called once the preview publisher is known).
    pub(crate) fn set_idle_builder(&self, builder: IdlePreviewBuilder) {
        self.state.lock().builder = Some(builder);
    }

    /// A stream session is about to open the capture device: mark session mode and
    /// tear down any idle pipeline with a BOUNDED join so the device is provably
    /// free before the program graph opens it. On a join timeout the device may not
    /// be released, so we FAIL CLOSED — the caller aborts the start rather than
    /// racing into a probable V4L2 `EBUSY` (Todo 10 items 2 + 6). `session_active`
    /// is set under the lock first (blocking any concurrent idle rebuild), then the
    /// lock is released for the possibly-blocking NULL join.
    pub(crate) fn enter_session(&self) -> Result<(), CaptureLeaseError> {
        let idle = {
            let mut state = self.state.lock();
            state.session_active = true;
            state.idle_source = None;
            state.idle.take()
        };
        if let Some(idle) = idle {
            if !idle.stop_bounded(IDLE_SUSPEND_TIMEOUT) {
                return Err(CaptureLeaseError::SuspendTimeout);
            }
        }
        Ok(())
    }

    /// Mark that the live session is a same-codec PASSTHROUGH graph: there is no
    /// encoder to tap, so a connecting preview consumer is told `passthrough-active`
    /// (streaming preview is unavailable this iteration) instead of an empty feed.
    /// Cleared by [`Self::leave_session`]. Called after [`Self::enter_session`].
    pub(crate) fn enter_passthrough(&self) {
        self.state.lock().passthrough_active = true;
    }

    /// Install the realized session leg, applying the current desired-active state
    /// (so an already-connected consumer resumes the instant the session starts).
    pub(crate) fn install(&self, mut leg: PreviewLeg) {
        let mut state = self.state.lock();
        if state.active {
            leg.activate();
        } else {
            leg.deactivate();
        }
        state.leg = Some(leg);
    }

    /// The stream session has fully torn down (device released): drop the program
    /// leg, leave session mode, and re-arm the idle pipeline if a consumer is still
    /// connected. Replaces the old `clear()` — always call this after teardown.
    pub(crate) fn leave_session(&self) {
        let mut state = self.state.lock();
        state.leg = None;
        state.session_active = false;
        state.passthrough_active = false;
        let _ = Self::reconcile_idle(&mut state);
    }

    /// Bring the idle-mode pipeline into agreement with the desired-active flag and
    /// the applied source: build+play one for `applied_source` when a consumer wants
    /// frames and none runs (or the running one previews a stale source), tear one
    /// down when no consumer wants frames. Returns the typed failure to surface, or
    /// `None` on success/no-op. A no-op in session mode (the program tap serves
    /// preview then, and the device is unavailable for a second pipeline).
    fn reconcile_idle(state: &mut SharedPreviewLegState) -> Option<PreviewSourceFailure> {
        if state.session_active {
            return None;
        }
        if !state.active {
            if let Some(idle) = state.idle.take() {
                idle.stop();
            }
            state.idle_source = None;
            return None;
        }
        // A consumer wants frames: an applied source is required.
        let Some(id) = state.applied_source.clone() else {
            if let Some(idle) = state.idle.take() {
                idle.stop();
            }
            state.idle_source = None;
            state.last_failure = Some(PreviewSourceFailure::NoSourceApplied);
            return Some(PreviewSourceFailure::NoSourceApplied);
        };
        // Already previewing exactly this source — keep the warm pipeline.
        if state.idle.is_some() && state.idle_source.as_deref() == Some(id.as_str()) {
            return None;
        }
        // (Re)build for the applied source. Tear down any stale pipeline first.
        if let Some(idle) = state.idle.take() {
            idle.stop();
        }
        state.idle_source = None;
        let builder = state.builder.as_ref()?;
        match builder(&id) {
            IdleBuildOutcome::Built(pipeline) => {
                state.idle = Some(pipeline);
                state.idle_source = Some(id);
                state.last_failure = None;
                None
            }
            IdleBuildOutcome::Failed(failure) => {
                state.last_failure = Some(failure);
                Some(failure)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn desired_active(&self) -> bool {
        self.state.lock().active
    }

    #[cfg(test)]
    pub(crate) fn has_leg(&self) -> bool {
        self.state.lock().leg.is_some()
    }

    #[cfg(test)]
    pub(crate) fn session_active(&self) -> bool {
        self.state.lock().session_active
    }

    #[cfg(test)]
    pub(crate) fn has_idle(&self) -> bool {
        self.state.lock().idle.is_some()
    }

    #[cfg(test)]
    pub(crate) fn last_failure(&self) -> Option<PreviewSourceFailure> {
        self.state.lock().last_failure
    }
}

impl LegControl for SharedPreviewLeg {
    fn activate(&self, input_id: Option<&str>) -> PreviewActivation {
        let mut state = self.state.lock();
        if let Some(id) = input_id {
            if state.applied_source.as_deref() != Some(id) {
                state.applied_source = Some(id.to_owned());
            }
            state.last_failure = None;
        }
        state.active = true;
        // A passthrough stream has no encoder to tap: report the distinct reason
        // rather than an empty feed or a spurious idle-pipeline build.
        if state.passthrough_active {
            state.last_failure = Some(PreviewSourceFailure::PassthroughActive);
            return PreviewActivation::Failed(PreviewSourceFailure::PassthroughActive);
        }
        if let Some(leg) = state.leg.as_mut() {
            leg.activate();
        }
        match Self::reconcile_idle(&mut state) {
            Some(failure) => PreviewActivation::Failed(failure),
            None => PreviewActivation::Active,
        }
    }

    fn deactivate(&self) {
        let mut state = self.state.lock();
        state.active = false;
        if let Some(leg) = state.leg.as_mut() {
            leg.deactivate();
        }
        let _ = Self::reconcile_idle(&mut state);
    }
}
