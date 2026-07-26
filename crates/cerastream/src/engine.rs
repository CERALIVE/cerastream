//! The bin-side `EngineControl` adapter — the "first boot" assembly (Task 29).
//!
//! This is the seam ADR-0002 (`cerastream-ipc::engine`) defines: the IPC server
//! dispatches the eight v1 control methods into an [`EngineControl`], and the
//! engine produces runtime events through the [`EventBus`]. It lives in the bin
//! rather than `cerastream-core` because it must wire `cerastream-hal` and
//! `cerastream-transport`, both of which depend on core — so a core-side impl
//! would be a dependency cycle (ARCHITECTURE §1; ADR-0002 permits a bin adapter).
//!
//! It composes the live program graph the crate primitives describe but never
//! assemble together: two caps-normalized `videotestsrc` legs into one
//! `fallbackswitch` (the input switcher, §4), the HAL-selected encoder (§3), and
//! `mpegtsmux → appsink`, whose callback hands each encoded buffer to a
//! `dyn Transport` (the ADR-0001 egress seam). A 20 ms `BalancerRunner` thread
//! reads `Transport::stats` and writes the encoder bitrate; a switch-src pad probe
//! meters the ≤2-frame switch gap (§4); the `SwitchEngine` carries switch
//! state/ordering. Generic profile only (x264enc) — real capture sources plug in
//! behind the same `SwitchEngine`/`fallbackswitch` seam on hardware.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use async_trait::async_trait;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;
use tokio::sync::broadcast;

use cerastream_core::config::Config;
use cerastream_core::graph::{Overrides, Resolution, VideoCodec};
use cerastream_core::liveness::FrameLiveness;
use cerastream_core::preview::{PreviewEvent, RemoteSessionManager, StunConfig};
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, InputKind, NullSink};
use cerastream_core::switching::SwitchEngine;
use cerastream_hal::{BitrateUnit, HardwareKind};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{ActiveEncode, Event};
use cerastream_ipc::messages::{
    AppliedBitrate, BitrateControl, GetCapabilitiesResult, ListDevicesParams, ListDevicesResult,
    MediaClass, PreviewAvailability, PreviewSessionParams, PreviewSessionResult,
    ReloadConfigParams, ReloadConfigResult, SetBitrateParams, SetBitrateResult, StartParams,
    StartResult, StopParams, StopResult, StreamState, SwitchAudioParams, SwitchAudioResult,
    SwitchInputParams, SwitchInputResult, VideoPassthrough,
};
use cerastream_ipc::EventBus;
use cerastream_transport::reconnect::ReconnectController;
use cerastream_transport::{Transport, TransportConfig, TransportError};

use crate::spool::DiskSpool;

mod preview;
mod preview_leg;
mod preview_publish;
mod session;
mod transport;
#[cfg(test)]
pub(crate) use self::session::{resolve_overrides, resolve_session_encode, ResolvedEncode};
#[cfg(test)]
pub(crate) use self::transport::{map_protocol, ReconnectArm};
mod audio;
mod audio_meter;
mod buffering;
mod build;
mod capture;
mod capture_rebind;
mod capture_resilience;
mod devices;
mod encode;
mod hardware;
mod lifecycle;
mod network;
mod pipeline;
mod probe;
mod state;
mod types;
pub(crate) use self::preview_leg::SharedPreviewLeg;
#[cfg(test)]
pub(crate) use self::preview_leg::{IdleBuildOutcome, IdlePreviewBuilder};
#[cfg(test)]
pub(crate) use self::preview_publish::select_idle_device;
// The moved tests reach these `cerastream-core` preview types through `super::`;
// they have no non-test caller left in `engine.rs`, so gate the re-export.
#[cfg(test)]
pub(crate) use cerastream_core::preview::{LegControl, PreviewActivation, PreviewSourceFailure};
// Session-build helpers moved to `engine::session`; these external symbols now
// have only `#[cfg(test)]` callers left in `engine.rs` (Session::fake) or in the
// moved test modules (reached via `super::`), so gate them to the test build.
#[cfg(test)]
pub(crate) use cerastream_core::liveness::DEFAULT_STALL_MS;
#[cfg(test)]
pub(crate) use cerastream_core::preview::{splice_preview, PreviewLegSpec};
#[cfg(test)]
pub(crate) use cerastream_core::switching::SwitchPolicy;
#[cfg(test)]
pub(crate) use cerastream_ipc::messages::clamp_audio_delay_ms_signed;

pub(crate) use self::state::{
    decide_passthrough, static_passthrough_eligibility, GopProbe, PassthroughDecision, SessionMode,
};
pub(crate) use self::types::{mark_chunk_discontinuous, reconnect_reject_reason};
// These re-exports have no production caller; the moved test modules reach them
// through `super::*`, so gate them to the test build to avoid unused-import errors.
#[cfg(test)]
pub(crate) use self::state::PassthroughIneligible;
#[cfg(test)]
pub(crate) use self::types::{
    set_discontinuity_indicator, DiscontinuityError, TS_DISCONTINUITY_BIT, TS_PACKET_LEN,
};

// Public API surface preserved for `run.rs` (crate::engine::…).
pub use self::hardware::{hardware_override_warning, resolve_hardware_kind, HardwareProbes};

// The engine facade's own production use of relocated helpers.
use self::audio::ProgramAudioBranch;
use self::devices::map_devices;
use self::encode::{
    clamp_audio_delay_ms, floor_bitrate_kbps, set_audio_delay, set_encoder_bitrate,
};
use self::pipeline::{kbps_to_bps_i32, wait_switch_gap};

// The moved #[cfg(test)] test modules reach these relocated items through
// `super::`; they have no non-test caller left in engine.rs, so gate the
// re-exports (which the pure-LOC counter excludes) to avoid unused-import errors.
#[cfg(test)]
pub(crate) use self::audio::{attach_device_audio, attach_silence_audio, resolve_audio_codec};
#[cfg(test)]
pub(crate) use self::audio_meter::StreamingLevelTap;
#[cfg(test)]
pub(crate) use self::capture::{
    auto_input_kind, capture_input_codec_token, capture_intent_from_pipeline, explicit_input_kind,
    input_kind_decoder_codec, libuvc_matched_kind, network_leg, resolve_input_kind, CaptureIntent,
};
#[cfg(test)]
pub(crate) use self::devices::{
    caps_for, capture_family_from_caps, capture_video_devices, current_modes, device_capture_kind,
    driver_is_hdmi_rx, map_devices_with, CaptureFamily, MAX_CAPS_PER_DEVICE,
};
#[cfg(test)]
pub(crate) use self::encode::{
    build_encode_tail_spec, encoder_bitrate_property, encoder_bitrate_unit, leg_output_caps, make,
    resolved_encode_wire, set_audio_delay_signed, streaming_status, video_codec_label,
};
#[cfg(test)]
pub(crate) use self::hardware::{
    default_video_codec, detect_hardware_kind, resolve_video_codec, source_kind_from_pipeline,
};
#[cfg(test)]
pub(crate) use self::network::{
    attach_embedded_audio, build_network_video_branch, install_predecode_codec_sniffer,
    network_embedded_audio_enabled, network_source_elements, resolve_network_audio_branch,
    NetworkAudioBranch,
};
#[cfg(test)]
pub(crate) use self::pipeline::{bitrate_loop, bus_loop, egress_chunk};
#[cfg(test)]
pub(crate) use self::probe::{
    classify_gop, network_input_codec_token, NetworkCodecCell, GOP_PROBE_MAX,
};
#[cfg(test)]
pub(crate) use cerastream_core::switching::DEFAULT_AUDIO_CAPS;

/// Normalized output caps every input leg is reconciled to, so a switch never
/// renegotiates the encoder (the ≤2-frame switch contract, ARCHITECTURE §4).
const OUTPUT_CAPS: &str = "video/x-raw,format=I420,width=640,height=480,framerate=30/1";

/// The two test-pattern legs the generic first-boot profile exposes.
const LEG_A: (&str, &str) = ("a", "ball");
const LEG_B: (&str, &str) = ("b", "smpte");

/// Hard ceiling on a `set-bitrate` request (Kbps); above it the request is an
/// out-of-range error rather than a silent clamp.
const MAX_BITRATE_CEILING_KBPS: u32 = 100_000;

/// GStreamer name of the `Role::AudioDelay` identity element (set by the graph
/// builder via `identity_named("a_delay", Role::AudioDelay)`).
const AUDIO_DELAY_ELEMENT: &str = "a_delay";

/// GStreamer name of the program-audio `level` tap that feeds the meter while a
/// stream owns the ALSA device (ADR-0007 §4 `Active ⇒ Meter(StreamingLeg)`).
const PROGRAM_LEVEL_ELEMENT: &str = "program_level";

/// `level` post interval for that tap: 100 ms ⇒ ≤10 Hz, matching the idle
/// sidecar's own interval and `LevelThrottle::MIN_EMIT_INTERVAL_US`.
const PROGRAM_LEVEL_INTERVAL_NS: u64 = 100_000_000;

/// One measured manual switch: the inter-buffer gap at the `fallbackswitch` src
/// pad between the last pre-switch buffer and the first post-switch buffer.
#[derive(Default)]
struct SwitchMetrics {
    last_buffer: Option<Instant>,
    pending: Option<(String, Instant)>,
    last_gap_ms: Option<f64>,
}

pub(crate) struct Leg {
    id: String,
    sink_pad: gst::Pad,
    /// The leg's source-subtree elements, retained so a mid-stream capture-leg
    /// teardown (a vanished device) can bring them to NULL and drop them from the
    /// pipeline. Populated for capture legs; empty for the test-pattern and
    /// network legs, which are never hotplug-reconciled.
    elements: Vec<gst::Element>,
    /// Whether this is a device-backed capture leg (subject to hotplug rebind),
    /// as opposed to a test-pattern fallback or a network ingest leg.
    is_capture: bool,
}

/// A live, streaming session: pipeline + transport + control threads.
pub(crate) struct Session {
    pipeline: gst::Pipeline,
    /// Which graph shape is live. `Passthrough` sessions carry no [`Self::switch`]
    /// or [`Self::encoder`], start no bitrate thread, and report
    /// `active_encode.passthrough = true`.
    mode: SessionMode,
    /// The input `fallbackswitch` — `None` in a passthrough session (a single
    /// source is muxed straight through, so there is no switch to drive).
    switch: Option<gst::Element>,
    /// The program encoder — `None` in a passthrough session (no re-encode). Every
    /// bitrate write site guards on this being `Some`.
    encoder: Option<gst::Element>,
    bitrate_unit: BitrateUnit,
    /// The encoder's real GObject bitrate property name (`bitrate`, or `bps` on
    /// RK3588's `mpp*`), resolved from the HAL at build time so every bitrate
    /// write targets the property the element actually exposes.
    bitrate_property: &'static str,
    legs: Vec<Leg>,
    transport: Arc<dyn Transport>,
    /// The connect parameters the appsink negotiated, kept so an in-process
    /// reconnect can re-`start` the SAME transport without a config round-trip.
    transport_cfg: TransportConfig,
    /// In-process reconnect policy (ported backoff + bounded attempt window),
    /// driven by the supervision loop when `reconnect_request` is raised.
    reconnect: ReconnectController,
    /// Raised (non-blocking) by the appsink callback on a transport send failure;
    /// drained by the supervision loop to drive `stop`→backoff→`start`.
    reconnect_request: Arc<AtomicBool>,
    switch_engine: SwitchEngine,
    metrics: Arc<Mutex<SwitchMetrics>>,
    liveness: Arc<FrameLiveness>,
    /// Program-owned device⇄silence audio branch feeding the program `mpegtsmux`
    /// (Task 17). Present only for the `device` audio plan (a selected ALSA leg
    /// with a silence failover companion); the `default`/silence and network
    /// embedded plans mux audio without a runtime-driven switch, and `none` builds
    /// no audio at all. A session-owned actuator thread drives its `active-pad`.
    audio: Option<Arc<Mutex<ProgramAudioBranch>>>,
    audio_stop: Arc<AtomicBool>,
    audio_thread: Option<JoinHandle<()>>,
    active_audio: Option<String>,
    /// The incoming (pre-decode) codec token of the active source, reported as
    /// `active_encode.input_codec`. Shared behind a mutex so a network leg's pad
    /// handler (a GStreamer streaming thread with no engine handle) can resolve it
    /// after the initial status publish; a compressed capture seeds it statically
    /// at build, a raw capture leaves it `None`.
    input_codec: Arc<Mutex<Option<String>>>,
    min_kbps: u32,
    max_bps: Arc<AtomicI32>,
    bitrate_stop: Arc<AtomicBool>,
    bitrate_thread: Option<JoinHandle<()>>,
    bus_stop: Arc<AtomicBool>,
    bus_thread: Option<JoinHandle<()>>,
    session_id: String,
    active: String,
    /// The active SRT receive profile / config the stream is running under (the
    /// `start.pipeline` profile name), reported on the streaming `Status` stream
    /// so CeraUI can show the operative config.
    active_profile: String,
    /// RESOLVED egress codec label (`"h264"`/`"h265"`) actually encoding, from the
    /// graph-resolved [`VideoCodec`] — reported as `active_encode.codec`, never the
    /// requested `StartParams.codec`. The reporter-of-record contract (Todo 10):
    /// the whole `encode_*` group mirrors the realized graph, set once in
    /// `build_session`.
    encode_codec: String,
    /// Realized resolution as wire `"WxH"` pixels (the [`leg_output_caps`] value,
    /// default `640x480` when unset) — `active_encode.resolution`.
    encode_resolution: String,
    /// Realized framerate in fps (the leg caps, default `30.0`) —
    /// `active_encode.framerate`.
    encode_framerate: f64,
    /// Runtime-selected decode element when transcoding a compressed capture
    /// (Todo 8's decoder-selection result); `None` for a source needing no decode.
    /// Reported as `active_encode.decoder`.
    encode_decoder: Option<String>,
    /// Disk-backed egress spool ring (Task 29), present only when `[spool]
    /// enabled`. `None` ⇒ flag OFF ⇒ the appsink→transport path is byte-identical
    /// to a build without the spool. While online the ring is bypassed and stays
    /// empty. The appsink callback holds its own `Arc` clone; this handle lets the
    /// reconnect seam drain the ring on recovery (marking the first replayed
    /// packet discontinuous). Engaging it on all-links-down is Task 31's job.
    spool: Option<Arc<DiskSpool>>,
    /// Replay-in-progress: set when a reconnect recovers an engaged spool, so the
    /// supervision loop drains the ring in bounded batches (`drain_tick`) instead
    /// of blocking the loop with one big flush. Cleared once the ring catches up
    /// (then the spool is back to live) or a mid-drain failure re-buffers.
    draining: bool,
    /// True until the first packet of the CURRENT drain session has been marked
    /// discontinuous — guarantees exactly one discontinuity rewrite across the
    /// whole (multi-tick) replay.
    drain_first_packet: bool,
    /// The GOP-preflight outcome (`"eligible"`/`"ineligible"`/`"unknown"`/
    /// `"skipped"`) reported as `active_encode.gop_probe_outcome`.
    gop_probe_outcome: &'static str,
    /// The GOP-preflight duration in ms when a probe ran; `None` when skipped.
    /// Reported as `active_encode.gop_probe_ms`.
    gop_probe_ms: Option<u64>,
    /// Capture inputs currently degraded (signal-less at start, or vanished
    /// mid-stream): they are absent from [`Self::legs`] but retain their device id
    /// so the hotplug rebind can restore them (Todo 35). The stream continues on
    /// the remaining legs; this list is the "degraded, not dead" record surfaced
    /// as a non-fatal `Event::Error` notice.
    degraded_inputs: Vec<String>,
    /// The context the mid-stream rebind re-splices a returned device's leg with —
    /// `Some` only for a capture-leg transcode session, `None` for test-pattern,
    /// network, and passthrough sessions (which are never hotplug-reconciled).
    rebind: Option<capture_rebind::CaptureRebindCtx>,
}

impl Session {
    fn leg_pad(&self, id: &str) -> Option<&gst::Pad> {
        self.legs.iter().find(|l| l.id == id).map(|l| &l.sink_pad)
    }

    /// Whether this session is a same-codec passthrough graph (no encoder/switch).
    fn is_passthrough(&self) -> bool {
        self.mode == SessionMode::Passthrough
    }

    /// The session's RESOLVED runtime encode state for `active_encode` reporting:
    /// the realized codec/resolution/framerate (never the requested params), the
    /// current `active` input, and the transcode decoder when present. Every
    /// session-bearing `Status` carries this (the engine is the reporter of record).
    fn active_encode(&self) -> ActiveEncode {
        ActiveEncode {
            codec: self.encode_codec.clone(),
            resolution: self.encode_resolution.clone(),
            framerate: self.encode_framerate,
            active_input: Some(self.active.clone()),
            decoder: self.encode_decoder.clone(),
            input_codec: self.input_codec.lock().clone(),
            passthrough: Some(self.is_passthrough()),
            gop_probe_outcome: Some(self.gop_probe_outcome.to_string()),
            gop_probe_ms: self.gop_probe_ms,
            frames_emitted: Some(self.liveness.count()),
            pipeline_playing: Some(self.pipeline.current_state() == gst::State::Playing),
        }
    }

    /// Tear the session down in the ADR-0005 order: stop the bitrate loop, bring
    /// the pipeline to NULL (which ends the appsink → transport sends), then close
    /// the transport, then stop the bus reader.
    fn teardown(&mut self) {
        self.audio_stop.store(true, Ordering::Release);
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        self.bitrate_stop.store(true, Ordering::Release);
        if let Some(h) = self.bitrate_thread.take() {
            let _ = h.join();
        }
        // The bus stop flag goes up BEFORE the NULL transition so the flush a
        // NULL transition produces cannot be re-published as a spurious
        // runtime_error after a clean stop; the join still happens last.
        self.bus_stop.store(true, Ordering::Release);
        let _ = self.pipeline.set_state(gst::State::Null);
        self.transport.stop();
        if let Some(h) = self.bus_thread.take() {
            let _ = h.join();
        }
    }
}

/// Test-only builder for a plugin-light session: an empty pipeline, two `identity`
/// stand-ins, and a caller-supplied transport whose `start()`/`stop()` the
/// lifecycle tests observe. No real encoder or egress — just enough structure for
/// the offloaded connect/play/teardown to run end to end.
#[cfg(test)]
impl Session {
    fn fake(transport: Arc<dyn Transport>) -> Session {
        let pipeline = gst::Pipeline::new();
        let switch = gst::ElementFactory::make("identity")
            .build()
            .expect("identity is a core GStreamer element");
        let encoder = gst::ElementFactory::make("identity")
            .build()
            .expect("identity is a core GStreamer element");
        Session {
            pipeline,
            mode: SessionMode::Transcode,
            switch: Some(switch),
            encoder: Some(encoder),
            bitrate_unit: BitrateUnit::KilobitsPerSecond,
            bitrate_property: "bitrate",
            legs: Vec::new(),
            transport,
            transport_cfg: TransportConfig::loopback(9000),
            reconnect: ReconnectController::with_defaults(),
            reconnect_request: Arc::new(AtomicBool::new(false)),
            switch_engine: SwitchEngine::new(SwitchPolicy::default()),
            metrics: Arc::new(Mutex::new(SwitchMetrics::default())),
            liveness: Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, 0)),
            audio: None,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            active_audio: None,
            input_codec: Arc::new(Mutex::new(None)),
            min_kbps: 500,
            max_bps: Arc::new(AtomicI32::new(kbps_to_bps_i32(6000))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active: LEG_A.0.to_string(),
            active_profile: String::new(),
            encode_codec: "h264".to_string(),
            encode_resolution: "640x480".to_string(),
            encode_framerate: 30.0,
            encode_decoder: None,
            spool: None,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome: "skipped",
            gop_probe_ms: None,
            degraded_inputs: Vec::new(),
            rebind: None,
        }
    }

    /// A test-only PASSTHROUGH session: no encoder, no switch, `mode = Passthrough`.
    /// Exercises the passthrough guards (`set-bitrate`/`reload-config` non-applied,
    /// `switch-input` restart-required) and the spawn-threads split without hardware.
    fn fake_passthrough(transport: Arc<dyn Transport>) -> Session {
        let mut session = Self::fake(transport);
        session.mode = SessionMode::Passthrough;
        session.switch = None;
        session.encoder = None;
        session.legs = Vec::new();
        session.input_codec = Arc::new(Mutex::new(Some("h264".to_string())));
        session.encode_codec = "h264".to_string();
        session.gop_probe_outcome = "eligible";
        session.gop_probe_ms = Some(1200);
        session
    }
}

/// The hook `start` builds its session through under test (see
/// [`Engine::test_session_factory`]); production always uses `build_session`.
#[cfg(test)]
type SessionFactory = dyn Fn() -> Result<Session, EngineError> + Send + Sync;

/// Test hook that stands in for the real probe-then-splice of one capture leg:
/// `Ok(Some(_))` = playable and spliced, `Ok(None)` = signal-less (degrade),
/// `Err` = a build failure. Keyed by device id so the degrade/rebind paths run
/// without hardware; production uses [`capture::probe_capture_leg_spec`] +
/// [`capture::realize_capture_leg`].
#[cfg(test)]
type LegRealizer = dyn Fn(
        &gst::Pipeline,
        &gst::Element,
        &str,
        usize,
    ) -> Result<Option<self::capture::RealizedCaptureLeg>, EngineError>
    + Send
    + Sync;

/// Run a session's blocking [`Session::teardown`] (thread joins + the GStreamer
/// NULL transition + transport close) on a `spawn_blocking` thread, so the async
/// IPC worker that called `stop`/`shutdown` stays free to answer other RPCs. The
/// whole ADR-0005 ordered sequence (pipeline NULL → transport close) lives inside
/// the single closure, never split.
async fn teardown_off_worker(mut session: Session) {
    let _ = tokio::task::spawn_blocking(move || session.teardown()).await;
}

struct Inner {
    session: Option<Session>,
    state: StreamState,
    counter: u64,
}

/// Last-published egress-spool telemetry, so [`Engine::buffering_tick`] only emits
/// a `Status` on a state edge (engage/drain or a newly-crossed disk-usage warning)
/// or on the rate-limited heartbeat — never on every run-loop iteration.
#[derive(Default)]
struct BufferingState {
    engaged: bool,
    warning: bool,
    last_publish_ms: u64,
}

/// The engine: holds the loaded config, the (at most one) live session, the event
/// bus, and a monotonic origin clock the watchdog gate reads.
pub struct Engine {
    cfg: Mutex<Config>,
    platform: HardwareKind,
    inner: Mutex<Inner>,
    bus: OnceLock<EventBus>,
    origin: Instant,
    /// On-demand WebRTC remote-preview sessions: the concurrent cap, signaling
    /// state, and per-session ICE-failure deadline (Task 30, ADR-0002 §5).
    remote_preview: Mutex<RemoteSessionManager>,
    /// STUN config the remote tier hands to `webrtcbin` (from the unified config).
    stun: StunConfig,
    /// Local preview WebSocket availability (enabled/port/bound), set once by
    /// `run.rs` after it attempts the bind, and reported verbatim on
    /// `get-capabilities` (Todo 13). Unset (tests, no server) reports `None`.
    preview_availability: OnceLock<PreviewAvailability>,
    /// Access-unit bus the spliced preview leg pushes onto (Todo 14). Set once by
    /// `run.rs` to the preview server's publisher; unset (tests, no server) means
    /// `build_session` splices no preview leg at all (byte-identical CI path).
    preview_publisher: OnceLock<broadcast::Sender<PreviewEvent>>,
    /// Shared activation bridge between the preview server's `LegControl` and the
    /// per-session live `PreviewLeg` (Todo 14). Created once; the same handle is
    /// handed to the server in `run.rs` and populated per session here.
    preview_leg: Arc<SharedPreviewLeg>,
    /// Committed snapshot `list-devices` reads. The hotplug `GstDeviceMonitor`
    /// (`cerastream-core::sources`) feeds it; the engine only reads — it never
    /// probes hardware, and reports an empty list until a monitor commits. Held as
    /// an `Arc<std::sync::Mutex<_>>` (not the engine's parking_lot `Mutex`) so
    /// `run.rs` can hand the SAME registry to `DeviceMonitor::start`, whose worker
    /// thread commits discovered devices into it.
    device_registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    /// Last-published egress-spool telemetry for the rate-limited buffering
    /// `Status` stream (Task 32), owned by [`Engine::buffering_tick`].
    buffering: Mutex<BufferingState>,
    /// The always-on audio-meter coordinator (ADR-0007, Todo 21): owns the idle
    /// `alsasrc → level → fakesink` sidecar + the lease FSM, driven by the run-loop
    /// tick and the stream start/stop lifecycle.
    audio_meter: Mutex<audio_meter::AudioMeter>,
    /// Latest program-audio `level` sample, published by the session's GStreamer bus
    /// thread and consumed by [`Engine::audio_meter_tick`]. This is what keeps the
    /// meter alive while a stream owns the ALSA device (ADR-0007 §4 `Active`).
    streaming_levels: audio_meter::StreamingLevelTap,
    /// Monotonic ms of the last periodic liveness `Status` heartbeat, owned by
    /// [`Engine::liveness_status_tick`]. `0` until the first heartbeat fires.
    liveness_heartbeat_ms: AtomicU64,
    /// Serializes `start`/`stop`/`shutdown`, each held across its ENTIRE body, so
    /// a teardown can never interleave with an in-flight build (the C2 race) and
    /// the offloaded blocking sections of one lifecycle call cannot overlap the
    /// next (C4). The short `inner` critical sections still nest INSIDE this lock
    /// and are never held across an `.await` or the blocking build/teardown.
    /// `tokio::sync::Mutex` (not `std`) keeps the guard `Send` and legal to hold
    /// across the `spawn_blocking().await` offloads. The responsive controls
    /// (`list-devices`, `set-bitrate`, `switch-*`) do NOT take it, so they stay
    /// answerable while a `start`/`stop` is mid-flight.
    lifecycle: tokio::sync::Mutex<()>,
    /// Test seam: when set, `start` builds its session through this hook (which
    /// can hand back a fake session whose transport sleeps in the offloaded
    /// connect, widening the lifecycle race) instead of the real
    /// GStreamer/transport assembly. Never compiled into the shipped binary.
    #[cfg(test)]
    test_session_factory: Mutex<Option<Arc<SessionFactory>>>,
    /// Test seam: when set, one capture leg's probe-then-splice is delegated to
    /// this hook (keyed by device id) instead of the real GStreamer probe/splice,
    /// so the degrade/rebind paths run without hardware. Never in the shipped
    /// binary.
    #[cfg(test)]
    test_leg_realizer: Mutex<Option<Arc<LegRealizer>>>,
}

impl Engine {
    /// Build an idle engine around a loaded config and a resolved hardware
    /// platform (Todo 38). Production callers pass
    /// [`resolve_hardware_kind`]'s result; the `Generic` (x264enc) profile drives
    /// the software first-boot test-pattern path.
    #[must_use]
    pub fn new(cfg: Config, platform: HardwareKind) -> Self {
        let stun = match cfg.preview.stun_server.clone() {
            Some(uri) => StunConfig::new(uri),
            None => StunConfig::disabled(),
        };
        let max_remote = cfg.preview.max_remote_sessions.max(1);
        Self {
            cfg: Mutex::new(cfg),
            platform,
            inner: Mutex::new(Inner {
                session: None,
                state: StreamState::Idle,
                counter: 0,
            }),
            bus: OnceLock::new(),
            origin: Instant::now(),
            remote_preview: Mutex::new(RemoteSessionManager::with_capacity(max_remote)),
            stun,
            preview_availability: OnceLock::new(),
            preview_publisher: OnceLock::new(),
            preview_leg: Arc::new(SharedPreviewLeg::default()),
            device_registry: Arc::new(std::sync::Mutex::new(DeviceRegistry::new(Arc::new(
                NullSink,
            )))),
            buffering: Mutex::new(BufferingState::default()),
            audio_meter: Mutex::new(audio_meter::AudioMeter::default()),
            streaming_levels: audio_meter::StreamingLevelTap::default(),
            liveness_heartbeat_ms: AtomicU64::new(0),
            lifecycle: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_session_factory: Mutex::new(None),
            #[cfg(test)]
            test_leg_realizer: Mutex::new(None),
        }
    }

    /// Attach the IPC event bus so the engine can publish runtime events. Called
    /// once, after the server is built and before it serves.
    pub fn set_bus(&self, bus: EventBus) {
        let _ = self.bus.set(bus);
    }

    /// The shared device registry `list-devices` reads, handed to
    /// `DeviceMonitor::start` in `run.rs` so the hotplug worker commits discovered
    /// capture devices into the SAME registry the engine reports from.
    #[must_use]
    pub fn device_registry(&self) -> Arc<std::sync::Mutex<DeviceRegistry>> {
        Arc::clone(&self.device_registry)
    }

    fn device_registry_guard(&self) -> std::sync::MutexGuard<'_, DeviceRegistry> {
        self.device_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish(&self, event: Event) {
        if let Some(bus) = self.bus.get() {
            bus.publish(event);
        }
    }

    /// Advance the always-on audio meter one run-loop tick: reconcile the selected
    /// ALSA device against the hotplug registry, poll a throttled level, and publish
    /// the resulting `audio-level` events. Driven from `run.rs` alongside the other
    /// periodic ticks.
    pub fn audio_meter_tick(&self) {
        let now = Instant::now();
        let registry = self.device_registry_guard();
        let mut meter = self.audio_meter.lock();
        let mut events = meter.tick(&registry, now);
        // AFTER the tick, so the tick's own reconcile has already resolved this
        // session's streaming identity for the sample about to be published.
        if let Some(level) = self.streaming_levels.take() {
            events.extend(meter.note_streaming_level(level, now));
        }
        drop(meter);
        drop(registry);
        for event in events {
            self.publish(event);
        }
    }

    /// Release the idle audio sidecar for a stream start (ADR-0007). `Ok` after the
    /// device is positively released (the program graph may now open it); `Err` is
    /// the typed `audio.device_busy`/`audio.start_failed` code the start fails with.
    fn audio_meter_begin_stream(&self) -> Result<(), &'static str> {
        let events = self.audio_meter.lock().begin_stream(Instant::now())?;
        for event in events {
            self.publish(event);
        }
        Ok(())
    }

    /// Name the ALSA device the program pipeline opened, so levels metered off its
    /// audio tail are attributed to that card rather than to the idle sidecar's.
    fn audio_meter_set_streaming_device(&self, device: Option<String>) {
        self.audio_meter.lock().set_streaming_device(device);
    }

    /// Confirm the program pipeline reached PLAYING (`started`) or failed to start.
    fn audio_meter_confirm_stream(&self, started: bool) {
        let mut meter = self.audio_meter.lock();
        if !started {
            meter.set_streaming_device(None);
        }
        let events = meter.confirm_stream(started, Instant::now());
        drop(meter);
        for event in events {
            self.publish(event);
        }
    }

    /// Return the idle sidecar to the device after a stream stop: begin the release
    /// (before teardown) and confirm it (after teardown), reacquiring the sidecar.
    fn audio_meter_stream_stopping(&self) {
        let events = self.audio_meter.lock().stream_stopping(Instant::now());
        for event in events {
            self.publish(event);
        }
    }

    fn audio_meter_stream_released(&self) {
        let mut meter = self.audio_meter.lock();
        meter.set_streaming_device(None);
        let events = meter.stream_released(Instant::now());
        drop(meter);
        for event in events {
            self.publish(event);
        }
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    /// Whether the unit is healthy for a WATCHDOG=1 ping: an idle engine is always
    /// healthy (no frames are expected); a streaming engine is healthy only while
    /// frames advance (the zombie-encode gate, ADR-0005).
    #[must_use]
    pub fn watchdog_healthy(&self) -> bool {
        let now = self.now_ms();
        let inner = self.inner.lock();
        match &inner.session {
            None => true,
            Some(s) => s.liveness.advancing_at(now),
        }
    }

    /// SIGTERM shutdown: tear down any live session in the ADR-0005 order. The IPC
    /// server is already stopped by the caller (shutdown ordering: IPC → pipeline
    /// NULL → transport close → notify).
    pub async fn shutdown(&self) {
        // Hold `lifecycle` across the whole teardown so a start() still mid-build
        // finishes and commits its session BEFORE we take it down — otherwise the
        // late commit escapes teardown (C2). Same mutex start()/stop() hold.
        let _lifecycle = self.lifecycle.lock().await;
        // Never hold `inner` across the blocking teardown (thread joins + NULL
        // transition): take the session out, then tear it down off the worker.
        let session = {
            let mut inner = self.inner.lock();
            inner.state = StreamState::Stopping;
            inner.session.take()
        };
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        // Drop the now-dead program preview leg and leave session mode: the device
        // is released, so re-arm the idle preview pipeline if a consumer is still
        // connected (Todo 58). The desired-active flag survives the transition.
        self.preview_leg.leave_session();
        self.inner.lock().state = StreamState::Idle;
    }
}

#[async_trait]
impl EngineControl for Engine {
    async fn start(&self, params: StartParams) -> Result<StartResult, EngineError> {
        self.start_impl(params).await
    }

    async fn stop(&self, params: Option<StopParams>) -> Result<StopResult, EngineError> {
        self.stop_impl(params).await
    }

    async fn reload_config(
        &self,
        params: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        let mut applied = params.clone();
        // A bitrate-bearing reload is a NO-OP during passthrough (no encoder to
        // drive) — report it honestly rather than let the loop think it adapted.
        let mut bitrate_control = None;
        let mut reason = None;
        if let Some(bitrate) = &params.bitrate {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                if let Some(encoder) = session.encoder.clone() {
                    if let Some(min) = bitrate.min_bitrate {
                        session.min_kbps = min;
                    }
                    if let Some(max) = bitrate.max_bitrate {
                        session
                            .max_bps
                            .store(kbps_to_bps_i32(max), Ordering::Relaxed);
                        set_encoder_bitrate(
                            &encoder,
                            session.bitrate_property,
                            session.bitrate_unit,
                            floor_bitrate_kbps(max, session.min_kbps),
                        );
                    }
                    bitrate_control = Some(BitrateControl::Encoder);
                } else {
                    bitrate_control = Some(BitrateControl::SourceFixed);
                    reason = Some("passthrough".to_string());
                }
            }
        }
        if let Some(audio) = applied.audio.as_mut() {
            // Idle-safe by design: the meter's selection policy sits above the lease,
            // so an operator changing the audio source while not streaming is exactly
            // when this must take effect (`switch-audio` is stream-only).
            if let Some(meter_device) = audio.meter_device.clone() {
                self.audio_meter.lock().set_preferred_device(meter_device);
            }
            if let Some(delay_ms) = audio.delay_ms.as_mut() {
                let clamped = clamp_audio_delay_ms(*delay_ms);
                let inner = self.inner.lock();
                if let Some(session) = inner.session.as_ref() {
                    set_audio_delay(&session.pipeline, clamped);
                }
                *delay_ms = clamped;
            }
        }
        Ok(ReloadConfigResult {
            applied,
            bitrate_control,
            reason,
        })
    }

    async fn set_bitrate(&self, params: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
        // Passthrough has no encoder to drive: return the typed non-applied result
        // (`applied` echoes the request, but `bitrate_control: source-fixed` +
        // `reason: passthrough` report it was NOT applied) rather than dereference a
        // `None` encoder or silently pretend adaptation happened.
        if session.encoder.is_none() {
            return Ok(SetBitrateResult {
                applied: AppliedBitrate {
                    max_bitrate: params.max_bitrate,
                },
                bitrate_control: Some(BitrateControl::SourceFixed),
                reason: Some("passthrough".to_string()),
            });
        }
        if params.max_bitrate < session.min_kbps || params.max_bitrate > MAX_BITRATE_CEILING_KBPS {
            return Err(EngineError::BitrateOutOfRange {
                min: session.min_kbps,
                max: MAX_BITRATE_CEILING_KBPS,
                got: params.max_bitrate,
            });
        }
        let encoder = session
            .encoder
            .clone()
            .expect("transcode session has an encoder");
        session
            .max_bps
            .store(kbps_to_bps_i32(params.max_bitrate), Ordering::Relaxed);
        // Cap the running encode down to the new ceiling, then floor it so a stale
        // 0/sub-floor encoder value is never written back as a 0 bitrate. Read back
        // through the encoder's real property name (`bps` on RK3588, else `bitrate`).
        let current_kbps = match session.bitrate_unit {
            BitrateUnit::KilobitsPerSecond => encoder.property::<u32>(session.bitrate_property),
            BitrateUnit::BitsPerSecond => encoder.property::<u32>(session.bitrate_property) / 1000,
        };
        let target_kbps =
            floor_bitrate_kbps(current_kbps.min(params.max_bitrate), session.min_kbps);
        set_encoder_bitrate(
            &encoder,
            session.bitrate_property,
            session.bitrate_unit,
            target_kbps,
        );
        drop(inner);

        self.publish(Event::Bitrate {
            seq: 0,
            current_bitrate: params.max_bitrate,
            max_bitrate: params.max_bitrate,
        });
        Ok(SetBitrateResult {
            applied: AppliedBitrate {
                max_bitrate: params.max_bitrate,
            },
            bitrate_control: Some(BitrateControl::Encoder),
            reason: None,
        })
    }

    async fn switch_input(
        &self,
        params: SwitchInputParams,
    ) -> Result<SwitchInputResult, EngineError> {
        // The gap wait spins up to 500 ms — it must run OUTSIDE the `inner`
        // lock (or every other IPC call and the watchdog ping block on it) and
        // off the async worker (it sleeps), hence the metrics Arc extraction
        // and spawn_blocking.
        let metrics = {
            let mut inner = self.inner.lock();
            let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
            // A passthrough graph has no `fallbackswitch` — every `switch-input`
            // fails with ONE machine-stable reason regardless of target eligibility;
            // the operator must restart the stream to change source.
            let Some(switch) = session.switch.clone() else {
                return Err(EngineError::ParamsInvalid(
                    "passthrough-restart-required: switch-input is unavailable during a \
                     same-codec passthrough stream; restart the stream to change source"
                        .to_string(),
                ));
            };
            let pad = session
                .leg_pad(&params.input_id)
                .cloned()
                .ok_or_else(|| EngineError::DeviceNotFound(params.input_id.clone()))?;
            session
                .switch_engine
                .switch_to(&params.input_id)
                .map_err(|e| EngineError::Internal(format!("switch: {e}")))?;
            {
                let mut m = session.metrics.lock();
                let pre = m.last_buffer.unwrap_or_else(Instant::now);
                m.pending = Some((params.input_id.clone(), pre));
            }
            switch.set_property("active-pad", &pad);
            session.active = params.input_id.clone();
            session.note_operator_switch(&params.input_id);
            Arc::clone(&session.metrics)
        };
        let gap_ms = tokio::task::spawn_blocking(move || wait_switch_gap(&metrics))
            .await
            .unwrap_or(None);
        eprintln!(
            "switch-input -> {} gap_ms={:.2}",
            params.input_id,
            gap_ms.unwrap_or(f64::NAN)
        );
        self.publish(Event::Switch {
            seq: 0,
            active_input: params.input_id.clone(),
            mode: params.mode,
            reason: Some("manual".to_string()),
            media_class: None,
        });
        Ok(SwitchInputResult {
            active_input: params.input_id,
            mode: params.mode,
        })
    }

    async fn switch_audio(
        &self,
        params: SwitchAudioParams,
    ) -> Result<SwitchAudioResult, EngineError> {
        let mode = params.mode.unwrap_or_default();
        let active = {
            let mut inner = self.inner.lock();
            let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
            let branch = session
                .audio
                .as_ref()
                .ok_or_else(|| EngineError::AudioDeviceNotFound(params.audio_input_id.clone()))?;
            let active = branch.lock().set_active_by_id(&params.audio_input_id)?;
            session.active_audio = Some(active.clone());
            active
        };
        self.publish(Event::Switch {
            seq: 0,
            active_input: active.clone(),
            mode,
            reason: Some("manual".to_string()),
            media_class: Some(MediaClass::Audio),
        });
        Ok(SwitchAudioResult {
            active_audio_input: active,
            mode,
        })
    }

    async fn list_devices(
        &self,
        _params: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        let registry = self.device_registry_guard();
        let devices: Vec<_> = registry.list().into_iter().cloned().collect();
        Ok(ListDevicesResult {
            devices: map_devices(&devices),
        })
    }

    async fn preview_session(
        &self,
        params: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        match params {
            PreviewSessionParams::Start { tier } => self.preview_start(tier),
            PreviewSessionParams::Signal {
                session_id,
                sdp,
                ice,
            } => self.preview_signal(session_id, sdp, ice),
            PreviewSessionParams::Stop { session_id } => self.preview_stop(session_id),
        }
    }

    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        self.capabilities_impl()
    }

    async fn audio_meter_snapshot(&self) -> Option<Event> {
        self.audio_meter.lock().snapshot()
    }
}

// Tests live under `engine/tests/` (a `tests` dir the pure-LOC counter excludes)
// yet stay DIRECT children of `engine` via `#[path]`, so their `use super::*` is
// unchanged. File-scope `#[path]` is relative to this file's dir (`src/`).
#[cfg(test)]
#[path = "engine/tests/general.rs"]
mod tests;

#[cfg(test)]
#[path = "engine/tests/discontinuity.rs"]
mod discontinuity_tests;

/// Task 31 — all-links-down detection + spool/drain coordination. These drive the
/// real production seams (`egress_chunk` producer, `drain_next`/`mark_chunk_
/// discontinuous`, and `Engine::{reconnect_tick,drain_tick}`) end to end.
#[cfg(test)]
#[path = "engine/tests/spool_coordination.rs"]
mod spool_coordination_tests;

/// Todo 8 — dynamic capture-format resolution + canonical input ids. Pure and
/// hardware-free: the format matrix, the explicit-override rule, the intent
/// reverse-map, the engine-typed device kind, and the `list-devices` ⊆
/// `switch-input` id-namespace contract (no GStreamer, no devices required).
#[cfg(test)]
#[path = "engine/tests/capture_source.rs"]
mod capture_source_tests;

/// Todo 35 (L6) — capture-leg resilience. The characterization proves the
/// fatal-signal-less-leg bug (one `not-negotiated` leg fails the whole switched
/// pipeline); the behavior tests prove the probe-before-splice degrade policy
/// (signal-less start survives with a playable leg, only-source-missing keeps the
/// typed failure, vanish→return rejoins on hotplug).
#[cfg(test)]
#[path = "engine/tests/capture_resilience.rs"]
mod capture_resilience_tests;
