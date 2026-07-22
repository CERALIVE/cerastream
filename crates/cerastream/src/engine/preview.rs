//! Preview concern extracted from the engine facade (E4, no behavior change).
//!
//! Owns the engine's two preview sources — the on-demand WebRTC remote sessions
//! and the session/idle [`SharedPreviewLeg`] bridge — plus the appsink publishers
//! that pump encoded access units onto the shared preview bus. The [`Engine`]
//! facade delegates its preview control methods here; as a child module this code
//! reaches the engine's private state directly, keeping preview state single-owned.

use std::sync::Arc;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;
use tokio::sync::broadcast;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::preview::{
    build_idle_preview_spec, mse_mime_from_init, mse_muxer_spec, AccessUnit, CodecConfig,
    Fmp4Segmenter, Fmp4Unit, IceCandidate, IdleMseMuxer, IdlePreviewPipeline, IdlePreviewSpec,
    LegControl, PlayOutcome, PreviewActivation, PreviewEvent, PreviewLeg, PreviewSourceFailure,
    RemoteSessionError, RemoteSessionEvent, SignalingInput,
};
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, SourceSpec};
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    PreviewAvailability, PreviewSessionResult, PreviewTier, PreviewTransport,
};

use super::{
    capture_video_devices, resolve_input_kind, resolve_leg_decoder, CaptureIntent, Engine,
};

// === FREE ITEMS ===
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

/// The bounded window `build_idle_preview_pipeline` watches for an async capture
/// open error (V4L2 `EBUSY`) before declaring the pipeline PLAYING.
const IDLE_PLAY_PROBE: Duration = Duration::from_millis(1500);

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

/// Map a typed remote-session error onto the IPC Tier-1 surface. The frozen
/// eight-member `RpcErrorCode` enum has no limit/session code, so the typed
/// `RejectedLimit` is carried as an internal error whose message is machine-stable
/// (`preview.rejected_limit:`); the authoritative typed value stays in
/// `cerastream-core` (ADR-0002 keeps the application enum frozen within the major).
fn map_remote_error(err: RemoteSessionError) -> EngineError {
    match err {
        RemoteSessionError::RejectedLimit { max } => EngineError::Internal(format!(
            "preview.rejected_limit: remote preview session limit reached (max {max})"
        )),
        RemoteSessionError::UnknownSession(id) => {
            EngineError::Internal(format!("preview.unknown_session: {id}"))
        }
        RemoteSessionError::Signaling(e) => {
            EngineError::Internal(format!("preview.signaling: {e}"))
        }
    }
}

/// Parse a browser `RTCIceCandidateInit` (`{ candidate, sdpMLineIndex }`) carried
/// in `preview-session` `signal`. Returns `None` for an absent/empty candidate.
fn parse_ice_candidate(ice: &serde_json::Value) -> Option<IceCandidate> {
    let candidate = ice.get("candidate")?.as_str()?;
    if candidate.is_empty() {
        return None;
    }
    let m_line = ice
        .get("sdpMLineIndex")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32;
    Some(IceCandidate::new(m_line, candidate))
}

/// Pump the preview leg's H.264 appsink onto the shared preview bus: each buffer
/// becomes a [`PreviewEvent::Au`] carrying its keyframe flag (a non-`DELTA_UNIT`
/// buffer is a keyframe) and µs PTS. A send with no subscribers is dropped
/// (leaky preview semantics) — never an error on the streaming thread. When
/// `mse_src` is set (idle preview), the SAME Annex-B access unit is also pushed
/// into the standalone MSE muxer's `appsrc` so an MSE-tier client is served fMP4.
pub(crate) fn attach_preview_publisher(
    sink: &gst_app::AppSink,
    publisher: broadcast::Sender<PreviewEvent>,
    mse_src: Option<gst_app::AppSrc>,
) {
    // A monotonic 30 fps timeline for the MSE muxer: the idle decode PTS can be
    // absent or non-monotonic (mppjpegdec "cannot generate pts"), and mp4mux's
    // aggregator stalls on out-of-order timestamps. Clean synthetic PTS keep the
    // fMP4 sample durations sane; a preview does not need frame-accurate timing.
    let mse_frame = std::sync::atomic::AtomicU64::new(0);
    const MSE_FRAME_STEP_US: u64 = 33_333;
    sink.set_property("emit-signals", false);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_us = buffer
                        .pts()
                        .map(|t| i64::try_from(t.useconds()).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                    if let Ok(map) = buffer.map_readable() {
                        if let Some(src) = &mse_src {
                            let n = mse_frame.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let ts = gst::ClockTime::from_useconds(n * MSE_FRAME_STEP_US);
                            let mut mbuf = gst::Buffer::from_mut_slice(map.as_slice().to_vec());
                            if let Some(b) = mbuf.get_mut() {
                                b.set_pts(ts);
                                b.set_dts(ts);
                                b.set_duration(gst::ClockTime::from_useconds(MSE_FRAME_STEP_US));
                            }
                            let _ = src.push_buffer(mbuf);
                        }
                        let _ = publisher.send(PreviewEvent::Au(AccessUnit::new(
                            keyframe,
                            pts_us,
                            map.as_slice().to_vec(),
                        )));
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Pump the idle preview's fragmented-MP4 appsink onto the shared bus for MSE
/// consumers: the muxed byte stream is split into its init segment (emitted as a
/// [`CodecConfig::Mse`] so the browser opens its `SourceBuffer`) and its media
/// segments (emitted as [`PreviewEvent::MseSegment`]). The [`Fmp4Segmenter`] holds
/// partial boxes across appsink samples, so a fragment split across buffers is
/// only forwarded once whole.
fn attach_mse_preview_publisher(
    sink: &gst_app::AppSink,
    publisher: broadcast::Sender<PreviewEvent>,
) {
    let segmenter = std::sync::Mutex::new(Fmp4Segmenter::default());
    sink.set_property("emit-signals", false);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(buffer) = sample.buffer() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(map) = buffer.map_readable() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(mut seg) = segmenter.lock() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                for unit in seg.push(map.as_slice()) {
                    match unit {
                        Fmp4Unit::Init(init_segment) => {
                            let Some(mime) = mse_mime_from_init(&init_segment) else {
                                continue;
                            };
                            let _ = publisher.send(PreviewEvent::Config(CodecConfig::Mse {
                                mime,
                                init_segment,
                            }));
                        }
                        Fmp4Unit::Segment(bytes) => {
                            let _ = publisher.send(PreviewEvent::MseSegment(bytes));
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Build, publisher-attach, and start a standalone idle-preview pipeline (Todo 58)
/// off the first discovered capture device, reusing the same device→`InputKind`
/// resolution and decode-ladder selection the program leg uses. Returns `None`
/// when no device is discoverable or any build step fails — the WebSocket stays
/// silent and the client's media watchdog surfaces a calm "no video" reason, so a
/// missing camera degrades honestly rather than erroring.
/// Select the applied capture device by id from the discovered set — NEVER the
/// first discovered device (Todo 10 item 1: applied-source selection). An id
/// matching no device is [`PreviewSourceFailure::SourceUnavailable`].
pub(crate) fn select_idle_device<'a>(
    devices: &'a [DiscoveredDevice],
    input_id: &str,
) -> Result<&'a DiscoveredDevice, PreviewSourceFailure> {
    devices
        .iter()
        .find(|d| d.id == input_id)
        .ok_or(PreviewSourceFailure::SourceUnavailable)
}

/// Build, publisher-attach, and start a standalone idle-preview pipeline (Todo 58)
/// off the capture device whose id is the applied `input_id` — NEVER the first
/// discovered device (Todo 10 item 1: applied-source selection). An unknown id or a
/// vanished device is [`PreviewSourceFailure::SourceUnavailable`]; a device held
/// elsewhere is [`PreviewSourceFailure::DeviceBusy`]; any other build/PLAYING error
/// is [`PreviewSourceFailure::PipelineFailed`] — the connecting client sees a typed
/// failure frame, never a silent first-device fallback.
fn build_idle_preview_pipeline(
    registry: &std::sync::Mutex<DeviceRegistry>,
    platform: HardwareKind,
    publisher: &broadcast::Sender<PreviewEvent>,
    input_id: &str,
) -> IdleBuildOutcome {
    let devices = match registry.lock() {
        Ok(guard) => capture_video_devices(&guard),
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let device = match select_idle_device(&devices, input_id) {
        Ok(device) => device,
        Err(failure) => return IdleBuildOutcome::Failed(failure),
    };
    // Idle preview always re-encodes to H.264 for the WS tap, so the output codec
    // here does not affect the picked capture kind; H.264 keeps the prior behavior.
    let kind = match resolve_input_kind(
        CaptureIntent::Auto,
        device,
        &Overrides::default(),
        VideoCodec::H264,
    ) {
        Ok(kind) => kind,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::SourceUnavailable),
    };
    let decoder = match resolve_leg_decoder(&kind, platform) {
        Ok(decoder) => decoder,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let source = SourceSpec::build(kind);
    let spec = build_idle_preview_spec(&source, decoder.as_deref(), &IdlePreviewSpec::default());
    let mut pipeline = match IdlePreviewPipeline::realize(&spec) {
        Ok(pipeline) => pipeline,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let Some(sink) = pipeline.sink() else {
        return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed);
    };
    // Stand up the standalone MSE muxer so an MSE-tier client is served fMP4. It
    // is best-effort: a muxer build failure leaves WebCodecs preview fully working
    // (MSE clients just see no video), never failing the whole idle preview.
    let mse_src = match IdleMseMuxer::start(&mse_muxer_spec()) {
        Ok(muxer) => {
            if let Some(mse_sink) = muxer.sink() {
                attach_mse_preview_publisher(&mse_sink, publisher.clone());
            }
            let src = muxer.src();
            pipeline.set_mse_muxer(muxer);
            Some(src)
        }
        Err(_) => None,
    };
    attach_preview_publisher(&sink, publisher.clone(), mse_src);
    match pipeline.play_bounded(IDLE_PLAY_PROBE) {
        PlayOutcome::Playing => IdleBuildOutcome::Built(pipeline),
        PlayOutcome::Busy => IdleBuildOutcome::Failed(PreviewSourceFailure::DeviceBusy),
        PlayOutcome::Failed => IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    }
}

// === IMPL ENGINE (methods) ===
impl Engine {
    /// Record the local preview WebSocket bind outcome so `get-capabilities`
    /// reports it (Todo 13). Called once by `run.rs`; a failed/absent bind still
    /// reports `bound: false` (never blocks `READY=1`).
    pub fn set_preview_availability(&self, availability: PreviewAvailability) {
        let _ = self.preview_availability.set(availability);
    }

    /// The shared preview-leg activation handle handed to the preview server as its
    /// `LegControl` (Todo 14). The server toggles it on the first/last consumer;
    /// the engine installs the live leg into the same handle at `build_session`.
    #[must_use]
    pub fn preview_leg_control(&self) -> Arc<dyn LegControl> {
        Arc::clone(&self.preview_leg) as Arc<dyn LegControl>
    }

    /// Attach the preview server's access-unit publisher (Todo 14). Once set,
    /// `build_session` splices the fixed-H.264 preview leg and pumps its appsink
    /// onto this bus; unset (no server) leaves the session preview-free.
    ///
    /// The same publisher also feeds the standalone idle-preview pipeline (Todo
    /// 58): wiring it here installs the idle-pipeline builder into the director,
    /// capturing the device registry + platform so a preview client connecting to
    /// an idle engine gets a fresh capture→encode pipeline off the same device.
    pub fn set_preview_publisher(&self, publisher: broadcast::Sender<PreviewEvent>) {
        let registry = Arc::clone(&self.device_registry);
        let platform = self.platform;
        let builder_publisher = publisher.clone();
        self.preview_leg.set_idle_builder(Box::new(move |input_id| {
            build_idle_preview_pipeline(&registry, platform, &builder_publisher, input_id)
        }));
        let _ = self.preview_publisher.set(publisher);
    }

    pub(crate) fn preview_start(
        &self,
        tier: PreviewTier,
    ) -> Result<PreviewSessionResult, EngineError> {
        match tier {
            PreviewTier::Webrtc => {
                let session_id = {
                    let mut mgr = self.remote_preview.lock();
                    mgr.open(self.stun.clone(), self.now_ms())
                        .map_err(map_remote_error)?
                };
                self.publish_preview(&session_id, "starting");
                Ok(PreviewSessionResult {
                    session_id,
                    tier: PreviewTier::Webrtc,
                    transport: PreviewTransport::Webrtc { sdp: None },
                })
            }
            PreviewTier::Webcodecs => Err(EngineError::PreviewUnsupportedTier(
                "webcodecs preview is bridged by CeraUI over the preview UDS (ADR-0002 §5), \
                 not the engine control plane"
                    .to_string(),
            )),
        }
    }

    pub(crate) fn preview_signal(
        &self,
        session_id: String,
        sdp: Option<String>,
        ice: Option<serde_json::Value>,
    ) -> Result<PreviewSessionResult, EngineError> {
        {
            let mut mgr = self.remote_preview.lock();
            if let Some(sdp) = sdp {
                mgr.signal(&session_id, SignalingInput::RemoteAnswer(sdp))
                    .map_err(map_remote_error)?;
            }
            if let Some(candidate) = ice.as_ref().and_then(parse_ice_candidate) {
                mgr.signal(&session_id, SignalingInput::RemoteCandidate(candidate))
                    .map_err(map_remote_error)?;
            }
        }
        Ok(PreviewSessionResult {
            session_id,
            tier: PreviewTier::Webrtc,
            transport: PreviewTransport::Webrtc { sdp: None },
        })
    }

    pub(crate) fn preview_stop(
        &self,
        session_id: String,
    ) -> Result<PreviewSessionResult, EngineError> {
        let was_live = {
            let mut mgr = self.remote_preview.lock();
            let known = mgr.signal(&session_id, SignalingInput::Close).is_ok();
            mgr.close(&session_id);
            known
        };
        // Only sessions that were actually alive get a "stopped" event — a stale
        // id (already failed/timed out) already had its terminal event published.
        if was_live {
            self.publish_preview(&session_id, "stopped");
        }
        Ok(PreviewSessionResult {
            session_id,
            tier: PreviewTier::Webrtc,
            transport: PreviewTransport::Webrtc { sdp: None },
        })
    }

    fn publish_preview(&self, session_id: &str, phase: &str) {
        self.publish(Event::Preview {
            seq: 0,
            session_id: session_id.to_string(),
            phase: phase.to_string(),
        });
    }

    /// Sweep remote-preview ICE deadlines: any session that has not reached
    /// connected within the 30 s budget is failed with a typed
    /// `PreviewSessionFailed`, its `webrtcbin` resources released, and its slot
    /// freed. Driven from the `run` supervision loop (no extra thread).
    pub fn sweep_preview_timeouts(&self) {
        let failed: Vec<RemoteSessionEvent> = {
            let mut mgr = self.remote_preview.lock();
            let events = mgr.poll_ice_timeouts(self.now_ms());
            for event in &events {
                if let RemoteSessionEvent::Failed { session_id, .. } = event {
                    mgr.close(session_id);
                }
            }
            events
        };
        for event in failed {
            self.publish_preview(event.session_id(), event.phase());
        }
    }
}
