//! The shared session/idle preview director extracted from the preview concern
//! (E5, no behavior change).
//!
//! Owns [`SharedPreviewLeg`] — the single-locked state machine bridging the
//! WebSocket server's [`LegControl`] to whichever preview source is live (the
//! program-encoder tap while streaming, a standalone idle capture pipeline while
//! idle) — plus the [`IdleBuildOutcome`] contract the publisher module fulfils.

mod capture_geometry;
mod retirement;

#[cfg(test)]
mod retirement_tests;

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use cerastream_core::preview::{
    CodecConfig, IdlePreviewPipeline, LegControl, PreviewActivation, PreviewLeg,
    PreviewSourceFailure,
};
use cerastream_core::sources::DiscoveredDevice;

pub(crate) use self::capture_geometry::{describe_geometry, CaptureGeometryStore};
use super::devices::capture_video_devices;
use super::held_devices::Closed;
use super::preview_publish::{attach_session_preview_publisher, IdleKey, IdlePlanner};
use super::Engine;
use cerastream_core::preview::leg_control::PreviewCapture;

/// A test's stand-in for the [`IdlePlanner`]: the pipeline for an applied device id.
#[cfg(test)]
pub(crate) type IdlePreviewBuilder = Box<dyn Fn(&str) -> IdleBuildOutcome + Send + Sync>;

/// The result of one idle-pipeline build attempt for a resolved applied device id.
pub(crate) enum IdleBuildOutcome {
    /// A realized, playing, publisher-attached pipeline for the applied device,
    /// plus the device it holds open through libuvc (`None` for every capture
    /// family that keeps its `/dev/videoN` alive).
    Built(IdlePreviewPipeline, Option<Box<DiscoveredDevice>>),
    /// A typed failure (device gone / busy / build or PLAYING error) to surface to
    /// the connecting preview client.
    Failed(PreviewSourceFailure),
    /// A realized graph whose start failed still needs acknowledged cleanup.
    CleanupRequired(IdlePreviewPipeline, PreviewSourceFailure),
}

/// Why the capture-lease handoff to the program graph could not complete. The
/// idle-preview pipeline must reach NULL (release the device) before `build_session`
/// opens the same device; if the bounded join times out the engine fails the start
/// closed rather than racing into a probable V4L2 `EBUSY` (Todo 10 item 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureLeaseError {
    PreviewEncoderBusy,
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
/// it stops (re-arming the idle pipeline if a consumer still wants it).
/// `idle_ops` serializes handoff and redial while `state` is unlocked for
/// inventory checks and camera opens.
pub(crate) struct SharedPreviewLeg {
    idle_ops: Mutex<()>,
    state: Mutex<SharedPreviewLegState>,
    /// Independent of camera lifetime so geometry can be read during an open.
    geometry: Arc<CaptureGeometryStore>,
    /// The fMP4 init the LIVE session's sidecar muxer already published. Its
    /// `mp4mux` emits `ftyp`+`moov` once per session, so every preview dial after
    /// the first has no other way to obtain it (see [`PreviewActivation::Resumed`]).
    ///
    /// Behind its own lock for the same reason as `geometry`, and additionally
    /// because the writer is the gst streaming thread inside the appsink callback.
    /// Reset wherever the leg it belongs to is replaced or dropped, so it can never
    /// describe a muxer that no longer exists.
    session_mse_init: Arc<Mutex<Option<CodecConfig>>>,
}

#[derive(Default)]
struct SharedPreviewLegState {
    planner: Option<Arc<IdlePlanner>>,
    frame: PreviewCapture,
    idle_key: Option<IdleKey>,
    generation: u64,
    /// The program-tap leg (session mode); `None` while idle.
    leg: Option<PreviewLeg>,
    /// The standalone capture pipeline (idle mode); `None` while streaming.
    idle: Option<IdlePreviewPipeline>,
    /// One global capture/encoder fence, including across source-id changes.
    retiring: Option<Arc<IdlePreviewPipeline>>,
    /// The applied device id the current idle pipeline previews — used to detect a
    /// re-apply (a new source id) so the pipeline is rebuilt for the new device.
    idle_source: Option<String>,
    /// The device the idle pipeline holds open through libuvc, whose v4l2 node is
    /// therefore absent from the registry for as long as the preview runs. Kept so
    /// `list-devices` does not report the engine's OWN preview open as an unplug
    /// (see `engine::held_devices`). Always taken together with `idle`.
    idle_held: Option<Box<DiscoveredDevice>>,
    /// Inventory only: libuvc can detach the node before PLAYING returns.
    opening: Option<Box<DiscoveredDevice>>,
    /// The device the last idle pipeline held, until discovery can have it back.
    closed: Closed,
    /// The last applied capture-device id (CeraUI's `start.input_id`). Drives which
    /// device idle preview opens; survives session transitions so a re-arm after a
    /// stream reuses it. `None` ⇒ no source applied yet.
    applied_source: Option<String>,
    /// At least one preview consumer wants frames. Survives across session
    /// transitions so preview resumes automatically on the other side.
    active: bool,
    mse_consumers: usize,
    /// A stream session currently holds the capture device.
    session_active: bool,
    /// A same-codec PASSTHROUGH stream is live: there is no encoder to tap, so
    /// streaming preview is unavailable and the server reports `passthrough-active`.
    passthrough_active: bool,
    /// The optional live transcode tap was omitted because hardware was unavailable.
    session_failure: Option<PreviewSourceFailure>,
    /// The most recent idle activation failure, surfaced to a late-joining consumer.
    last_failure: Option<PreviewSourceFailure>,
    #[cfg(test)]
    builder: Option<IdlePreviewBuilder>,
}

impl SharedPreviewLegState {
    /// Detach the idle pipeline together with everything scoped to its lifetime,
    /// so a held-device record can never outlive the pipeline holding the device.
    fn take_idle(&mut self) -> Option<IdlePreviewPipeline> {
        self.idle_source = None;
        if let Some(device) = self.idle_held.take() {
            self.closed = Closed::new(vec![*device]);
        }
        self.idle.take()
    }
}

impl SharedPreviewLeg {
    /// Build the director, seeding the capture geometry from the persisted state
    /// so an idle preview opened before the first stream of this boot still follows
    /// the operator's configuration.
    pub(crate) fn new() -> Self {
        Self {
            idle_ops: Mutex::default(),
            state: Mutex::default(),
            geometry: Arc::new(CaptureGeometryStore::for_process()),
            session_mse_init: Arc::new(Mutex::new(None)),
        }
    }

    /// The slot the live session's MSE publisher stashes its init segment into.
    pub(crate) fn session_mse_init(&self) -> Arc<Mutex<Option<CodecConfig>>> {
        Arc::clone(&self.session_mse_init)
    }

    /// The geometry store the idle builder reads on every build, and `build_session`
    /// writes whenever it resolves an operator configuration.
    pub(crate) fn capture_geometry(&self) -> Arc<CaptureGeometryStore> {
        Arc::clone(&self.geometry)
    }

    /// Wire the idle-pipeline builder (called once the preview publisher is known).
    pub(super) fn set_planner(&self, planner: IdlePlanner) {
        self.state.lock().planner = Some(Arc::new(planner));
    }

    #[cfg(test)]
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
        let _ops = self.idle_ops.lock();
        let idle = {
            let mut state = self.state.lock();
            state.session_active = true;
            state.retire_idle();
            state.retiring.clone()
        };
        if let Some(idle) = idle {
            if !idle.stop_bounded(IDLE_SUSPEND_TIMEOUT) {
                return Err(CaptureLeaseError::PreviewEncoderBusy);
            }
            self.state.lock().poll_retiring();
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

    pub(crate) fn mark_session_preview_unavailable(&self) {
        self.state.lock().session_failure = Some(PreviewSourceFailure::PipelineFailed);
    }

    /// Install the realized session leg, applying the current desired-active state
    /// (so an already-connected consumer resumes the instant the session starts).
    pub(crate) fn install(
        &self,
        mut leg: PreviewLeg,
    ) -> Result<(), cerastream_core::graph::GraphError> {
        let mut state = self.state.lock();
        // A new leg brings a new sidecar muxer, so the init the previous one
        // published is dead — never replay it against this session's fragments.
        *self.session_mse_init.lock() = None;
        if state.mse_consumers > 0 {
            leg.enable_mse();
        }
        if state.active {
            leg.activate()?;
        } else {
            leg.deactivate()?;
        }
        state.leg = Some(leg);
        Ok(())
    }

    /// The stream session has fully torn down (device released): drop the program
    /// leg, leave session mode, and re-arm the idle pipeline if a consumer is still
    /// connected. Replaces the old `clear()` — always call this after teardown.
    pub(crate) fn leave_session(&self) {
        self.end_session();
        self.rearm_idle();
    }

    /// The first half of [`Self::leave_session`]: opens nothing.
    pub(in crate::engine) fn end_session(&self) {
        let _ops = self.idle_ops.lock();
        let mut state = self.state.lock();
        state.leg = None;
        state.session_active = false;
        state.passthrough_active = false;
        state.session_failure = None;
        *self.session_mse_init.lock() = None;
    }

    /// The second half: may wait for the camera. A no-op once a session is back.
    pub(in crate::engine) fn rearm_idle(&self) {
        let _ops = self.idle_ops.lock();
        let _ = Self::reconcile_idle(&mut self.state.lock());
    }

    pub(in crate::engine) fn refresh_idle(&self) {
        let _ops = self.idle_ops.lock();
        let mut state = self.state.lock();
        if !state.session_active && state.release_idle() {
            let _ = Self::reconcile_idle(&mut state);
        }
    }

    /// Bring the idle-mode pipeline into agreement with the desired-active flag and
    /// the applied source: build+play one for `applied_source` when a consumer wants
    /// frames and none runs (or the running one previews a stale source), tear one
    /// down when no consumer wants frames. Returns the typed failure to surface, or
    /// `None` on success/no-op. A no-op in session mode (the program tap serves
    /// preview then, and the device is unavailable for a second pipeline).
    fn reconcile_idle(
        state: &mut parking_lot::MutexGuard<'_, SharedPreviewLegState>,
    ) -> Option<PreviewSourceFailure> {
        if state.session_active {
            return None;
        }
        if !state.poll_retiring() {
            return state.release_failure();
        }
        if !state.active {
            state.release_idle();
            return None;
        }
        // A consumer wants frames: an applied source is required.
        let Some(id) = state.applied_source.clone() else {
            state.release_idle();
            state.last_failure = Some(PreviewSourceFailure::NoSourceApplied);
            return Some(PreviewSourceFailure::NoSourceApplied);
        };
        let Some(planner) = state.planner.clone() else {
            #[cfg(test)]
            return Self::reconcile_built(state, id);
            #[cfg(not(test))]
            return None;
        };
        let frame = state.frame.clone();
        let held = state.idle_held.clone();
        let closed = state.closed.clone();
        let previous = state.idle_key.clone();
        let result = parking_lot::MutexGuard::unlocked(state, || {
            planner.resolve(&id, &frame, held.as_deref(), &closed, previous.as_ref())
        });
        let (key, device) = match result {
            Ok(planned) => planned,
            Err(reason) => {
                state.idle_key = None;
                state.frame = PreviewCapture::default();
                if !state.release_idle() {
                    return state.release_failure();
                }
                state.last_failure = Some(reason);
                return Some(reason);
            }
        };
        // Already previewing exactly this source — keep the warm pipeline.
        if state.idle.is_some() && state.idle_key.as_ref() == Some(&key) {
            return None;
        }
        // (Re)build for the applied source. Tear down any stale pipeline first.
        if !state.release_idle() {
            return state.release_failure();
        }
        let frame = state.frame.clone();
        let closed = state.closed.clone();
        state.opening = (device.usb_attachment.is_some()
            && super::held_devices::releases_v4l2_node(&key.kind))
        .then(|| Box::new(device.clone()));
        let outcome = parking_lot::MutexGuard::unlocked(state, || {
            planner.open(&key, &device, &frame, &closed)
        });
        let opened = state.opening.take();
        if let Some(device) = opened.filter(|_| !matches!(outcome, IdleBuildOutcome::Built(..))) {
            state.closed = Closed::new(vec![*device]);
        }
        state.idle_key = Some(key);
        Self::install_idle(state, id, outcome)
    }

    #[cfg(test)]
    fn reconcile_built(
        state: &mut SharedPreviewLegState,
        id: String,
    ) -> Option<PreviewSourceFailure> {
        if state.idle.is_some() && state.idle_source.as_ref() == Some(&id) {
            return None;
        }
        if !state.release_idle() {
            return state.release_failure();
        }
        let outcome = state.builder.as_ref()?(&id);
        Self::install_idle(state, id, outcome)
    }

    fn install_idle(
        state: &mut SharedPreviewLegState,
        id: String,
        outcome: IdleBuildOutcome,
    ) -> Option<PreviewSourceFailure> {
        match outcome {
            IdleBuildOutcome::Built(pipeline, held) => {
                state.generation = state.generation.wrapping_add(1);
                state.idle = Some(pipeline);
                state.idle_source = Some(id);
                state.idle_held = held;
                state.last_failure = None;
                None
            }
            IdleBuildOutcome::Failed(failure) => {
                state.closed.done();
                state.last_failure = Some(failure);
                Some(failure)
            }
            IdleBuildOutcome::CleanupRequired(pipeline, failure) => {
                state.retiring = Some(Arc::new(pipeline));
                state.poll_retiring();
                state.last_failure = Some(failure);
                Some(failure)
            }
        }
    }

    /// The idle preview's capture device has left the registry: release it, and
    /// report whether a live pipeline was retired (not whether NULL completed).
    ///
    /// [`Self::reconcile_idle`] rebuilds only when the applied source *changes*, so
    /// without this a hot-unplugged device leaves `v4l2src` holding a handle to a
    /// `/dev/videoN` the kernel has already deleted — for the life of the process.
    /// Release must be acknowledged before the rebuild path may open another graph.
    ///
    /// One absence is deliberately NOT treated as an unplug: a device held through
    /// libuvc, whose `/dev/videoN` we detached ourselves. That absence is the engine's
    /// own doing (see `engine::held_devices`), it holds no v4l2 fd to leak, and
    /// tearing down on it would kill every healthy UVC preview.
    pub(crate) fn release_vanished_idle(&self, present: &[String]) -> bool {
        let _ops = self.idle_ops.lock();
        let idle = {
            let mut state = self.state.lock();
            state.poll_retiring();
            if state.session_active || state.idle_held.is_some() {
                return false;
            }
            match state.idle_source.as_deref() {
                Some(id) if !present.iter().any(|p| p == id) => {
                    state.retire_idle();
                    state.retiring.clone()
                }
                _ => None,
            }
        };
        let Some(idle) = idle else {
            return false;
        };
        let _ = idle.stop_bounded(IDLE_SUSPEND_TIMEOUT);
        self.state.lock().poll_retiring();
        true
    }

    /// Read both phases under one lock, then check USB without blocking the director.
    pub(super) fn present_device(&self) -> Option<DiscoveredDevice> {
        let device = {
            let state = self.state.lock();
            state
                .idle_held
                .as_deref()
                .or(state.opening.as_deref())?
                .clone()
        };
        (!super::held_devices::attachment_moved(&device)).then_some(device)
    }

    /// The device an idle preview has just closed.
    pub(super) fn closed(&self) -> Closed {
        self.state.lock().closed.clone()
    }

    /// The device the running idle preview holds open through libuvc, if any.
    ///
    /// Derived from the live pipeline, so it can never outlive it: the moment the
    /// preview is torn down this is empty again and a genuine unplug reports lost.
    pub(crate) fn held_device(&self) -> Option<DiscoveredDevice> {
        let state = self.state.lock();
        state
            .idle
            .is_some()
            .then(|| state.idle_held.as_deref().cloned())
            .flatten()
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

impl Engine {
    /// Hand the preview of a graph that was just built to the publisher.
    pub(super) fn attach_built_preview(
        &self,
        pipeline: &gstreamer::Pipeline,
        publisher: Option<tokio::sync::broadcast::Sender<cerastream_core::preview::PreviewEvent>>,
    ) {
        if let Some(publisher) = publisher {
            if let Some(mut leg) = PreviewLeg::from_pipeline(pipeline) {
                let init = self.preview_leg.session_mse_init();
                if let Err(error) = attach_session_preview_publisher(&mut leg, publisher, init)
                    .and_then(|()| self.preview_leg.install(leg))
                {
                    cerastream_core::jlog!(Error, "session preview installation refused: {error}");
                }
            }
        }
    }

    /// Release the idle preview when its capture device has vanished, so the engine
    /// does not sit on a dead `/dev/videoN` while idle.
    ///
    /// The streaming twin of this is [`Engine::capture_rebind_tick`], which reconciles
    /// live capture legs against the same registry. That tick returns early without a
    /// session, so the idle preview — the only capture holder while idle — had no
    /// presence reconciliation at all.
    pub fn preview_idle_vanish_tick(&self) {
        let present: Vec<String> = capture_video_devices(&self.device_registry_guard())
            .into_iter()
            .map(|d| d.id)
            .collect();
        self.preview_leg.release_vanished_idle(&present);
    }
}

impl LegControl for SharedPreviewLeg {
    fn mse_consumer_started(&self) {
        let mut state = self.state.lock();
        state.mse_consumers += 1;
        if let Some(leg) = state.leg.as_mut() {
            leg.enable_mse();
        }
    }

    fn mse_consumer_stopped(&self) {
        self.state.lock().mse_consumers -= 1;
    }

    fn activate(&self, input_id: Option<&str>) -> PreviewActivation {
        self.open_preview(input_id, PreviewCapture::default(), true)
            .unwrap_or(PreviewActivation::Active)
    }

    fn open_preview(
        &self,
        input_id: Option<&str>,
        capture: PreviewCapture,
        activate: bool,
    ) -> Option<PreviewActivation> {
        let _ops = self.idle_ops.lock();
        let mut state = self.state.lock();
        if state.session_active && !activate {
            return state.session_failure.map(PreviewActivation::Failed);
        }
        let generation = state.generation;
        if !state.session_active {
            state.frame = capture;
        }
        if let Some(id) = input_id {
            if state.applied_source.as_deref() != Some(id) {
                if state.session_active {
                    state.frame = PreviewCapture::default();
                }
                state.applied_source = Some(id.to_owned());
            }
            state.last_failure = None;
        }
        state.active = true;
        // A passthrough stream has no encoder to tap: report the distinct reason
        // rather than an empty feed or a spurious idle-pipeline build.
        if state.passthrough_active {
            state.last_failure = Some(PreviewSourceFailure::PassthroughActive);
            return Some(PreviewActivation::Failed(
                PreviewSourceFailure::PassthroughActive,
            ));
        }
        if let Some(reason) = state.session_failure {
            return Some(PreviewActivation::Failed(reason));
        }
        // A live session's program tap is already publishing: this only re-opens
        // the valve in front of it, and its sidecar muxer will not emit a second
        // init — so hand back the one it already emitted.
        if let Some(leg) = state.leg.as_mut() {
            if let Err(error) = leg.activate() {
                cerastream_core::jlog!(Error, "preview activation refused: {error}");
                state.last_failure = Some(PreviewSourceFailure::PipelineFailed);
                return Some(PreviewActivation::Failed(
                    PreviewSourceFailure::PipelineFailed,
                ));
            }
            return Some(PreviewActivation::Resumed(
                self.session_mse_init.lock().clone(),
            ));
        }
        match Self::reconcile_idle(&mut state) {
            Some(failure) => Some(PreviewActivation::Failed(failure)),
            None if !activate && generation == state.generation => None,
            None => Some(PreviewActivation::Active),
        }
    }

    fn session_failure(&self) -> Option<PreviewSourceFailure> {
        self.state.lock().session_failure
    }

    fn deactivate(&self) {
        let _ops = self.idle_ops.lock();
        let mut state = self.state.lock();
        state.active = false;
        if let Some(leg) = state.leg.as_mut() {
            if let Err(error) = leg.deactivate() {
                cerastream_core::jlog!(Error, "preview deactivation refused: {error}");
                state.last_failure = Some(PreviewSourceFailure::PipelineFailed);
            }
        }
        let _ = Self::reconcile_idle(&mut state);
    }
}
