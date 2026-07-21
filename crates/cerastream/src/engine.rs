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

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;
use tokio::sync::broadcast;

use cerastream_bitrate::{
    AdaptiveConfig, AimdConfig, BalancerKind, BalancerRunner, Config as BitrateConfig, LinkStats,
};
use cerastream_core::config::{Config, RelayProtocol};
use cerastream_core::graph::{
    self, config_mapping, AudioCodec, ElementSpec, EncodeSpec, Framerate, GraphError, GraphSpec,
    Overrides, PlatformProfile, RealizedGraph, Resolution, Role, SourceKind, VideoCodec,
};
use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
use cerastream_core::preview::{
    build_idle_preview_spec, mse_mime_from_init, mse_muxer_spec, splice_preview, AccessUnit,
    CodecConfig, Fmp4Segmenter, Fmp4Unit, IceCandidate, IdleMseMuxer, IdlePreviewPipeline,
    IdlePreviewSpec, LegControl, PlayOutcome, PreviewActivation, PreviewEvent, PreviewLeg,
    PreviewLegSpec, PreviewSourceFailure, RemoteSessionError, RemoteSessionEvent,
    RemoteSessionManager, SignalingInput, StunConfig,
};
use cerastream_core::sources::{
    srt_ingest_uri, CapsEntry, CapsSummary, DeviceKind, DeviceRegistry, DiscoveredDevice,
    InputKind, NullSink, SourceSpec, SRT_INGEST_DEFAULT_PORT,
};
use cerastream_core::switching::{
    SwitchEngine, SwitchPolicy, DEFAULT_AUDIO_CAPS, DEFAULT_FAILOVER_TIMEOUT_MS,
};
use cerastream_hal::{
    select_decoder, BitrateUnit, Codec, DecoderClass, DecoderCodec, DetectedDecoder, HardwareKind,
};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{ActiveEncode, Event};
use cerastream_ipc::messages::{
    clamp_audio_delay_ms_signed, AppliedBitrate, AudioConfig, BalancerAlgorithm, BitrateControl,
    BitrateRangeCaps, CaptureCap, CaptureDevice, CaptureDeviceKind, EncoderCaps,
    GetCapabilitiesResult, LatencyRangeCaps, ListDevicesParams, ListDevicesResult, MediaClass,
    PlatformCaps, PreviewAvailability, PreviewSessionParams, PreviewSessionResult, PreviewTier,
    PreviewTransport, ReloadConfigParams, ReloadConfigResult, SetBitrateParams, SetBitrateResult,
    StartParams, StartResult, StopParams, StopResult, StreamState, SwitchAudioParams,
    SwitchAudioResult, SwitchInputParams, SwitchInputResult, VideoCodec as WireVideoCodec,
    VideoPassthrough, VideoSourceCap,
};
use cerastream_ipc::EventBus;
use cerastream_transport::reconnect::{
    drive_reconnect, Clock, RealClock, ReconnectController, ReconnectOutcome, ReconnectState,
};
use cerastream_transport::{
    make_transport, RelayProtocol as TransportProtocol, Transport, TransportConfig, TransportError,
    PAYLOAD_FULL,
};

use crate::audio::{
    resolve_audio_plan, AudioAction, AudioActuator, AudioLeg, AudioPlan, DeviceModeNeedsDevice,
};
use crate::spool::{DiskSpool, DrainStep, SpoolBudget};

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

/// Injectable hardware-detection inputs (Todo 38).
///
/// [`HardwareProbes::real`] reads `/proc/device-tree/compatible`,
/// `/proc/device-tree/model`, and `/sys/class/dmi/id/product_name` fail-safe (any
/// read failure yields `None`); tests supply fixture closures so
/// [`resolve_hardware_kind`] is exercised without touching the host filesystem.
pub struct HardwareProbes {
    /// `/proc/device-tree/compatible` contents (the SoC `compatible` string list,
    /// NUL-separated), or `None`. This is the RELIABLE SoC marker — it always
    /// carries `rockchip,rk3588` on an RK3588 board even when `model` omits it.
    pub device_tree_compatible: Box<dyn Fn() -> Option<String>>,
    /// `/proc/device-tree/model` contents (NUL/whitespace-trimmed), or `None`.
    pub device_tree_model: Box<dyn Fn() -> Option<String>>,
    /// `/sys/class/dmi/id/product_name` contents (trimmed), or `None`.
    pub dmi_product_name: Box<dyn Fn() -> Option<String>>,
}

impl HardwareProbes {
    /// Production probes reading the real device-tree + DMI paths, failing safe to
    /// `None` on any read error (absent file, permission, non-UTF-8).
    #[must_use]
    pub fn real() -> Self {
        Self {
            device_tree_compatible: Box::new(|| read_probe_file("/proc/device-tree/compatible")),
            device_tree_model: Box::new(|| read_probe_file("/proc/device-tree/model")),
            dmi_product_name: Box::new(|| read_probe_file("/sys/class/dmi/id/product_name")),
        }
    }
}

/// Read a hardware-identity sysfs/procfs file, trimming the trailing NUL that
/// device-tree property strings carry plus surrounding whitespace. Any error maps
/// to `None` so a missing/unreadable path never propagates.
fn read_probe_file(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim_end_matches('\0').trim().to_string())
}

/// Resolve the engine's hardware platform (Todo 38): an explicit `[platform]
/// hardware` config key wins; otherwise auto-detect from the injected probes.
///
/// NEVER panics and NEVER selects a non-generic profile on an unknown/unreadable
/// host — [`HardwareKind::Generic`] is the floor (mirrors CeraUI's `isRealDevice`
/// fail-safe contract in `apps/backend/src/modules/system/device-detection.ts`).
#[must_use]
pub fn resolve_hardware_kind(cfg: &Config, probes: &HardwareProbes) -> HardwareKind {
    if let Some(token) = cfg.platform.hardware.as_deref() {
        return HardwareKind::from_identity(token).unwrap_or(HardwareKind::Generic);
    }
    detect_hardware_kind(probes)
}

/// Auto-detect the platform from device-tree / DMI markers, failing safe to
/// [`HardwareKind::Generic`] on an unreadable or unrecognised host.
///
/// `compatible` is checked BEFORE `model` because it is the reliable SoC marker:
/// boards like the Radxa ROCK 5B+ report `model` = "Radxa ROCK 5B+" (no SoC token)
/// while `compatible` still carries `rockchip,rk3588`. `model` remains a
/// belt-and-suspenders fallback for boards that name the SoC in the model string.
/// Mirrors CeraUI `isRealDevice()`'s compatible-first rule.
fn detect_hardware_kind(probes: &HardwareProbes) -> HardwareKind {
    for probe in [&probes.device_tree_compatible, &probes.device_tree_model] {
        if let Some(id) = probe() {
            let id = id.to_ascii_lowercase();
            if id.contains("rockchip") || id.contains("rk3588") {
                return HardwareKind::Rk3588;
            }
            if id.contains("jetson") || id.contains("tegra") {
                return HardwareKind::Jetson;
            }
        }
    }
    if let Some(product) = (probes.dmi_product_name)() {
        if product.to_ascii_lowercase().contains("n100") {
            return HardwareKind::N100;
        }
    }
    HardwareKind::Generic
}

/// Build the startup warning emitted when a `[platform].hardware` override is
/// active, naming BOTH the configured override token and what auto-detection
/// would otherwise have selected — so a silently-forced profile is visible in the
/// journal. Returns `None` when no override is set (detection is authoritative and
/// there is nothing to warn about). Pure so the message contract is unit-tested
/// without capturing stderr.
#[must_use]
pub fn hardware_override_warning(cfg: &Config, probes: &HardwareProbes) -> Option<String> {
    let override_token = cfg.platform.hardware.as_deref()?;
    let detected = detect_hardware_kind(probes).as_str();
    Some(format!(
        "warning: [platform].hardware override active: forcing '{override_token}' \
         (auto-detection would select '{detected}')"
    ))
}

/// GStreamer name of the video `fallbackswitch` the encode tail is spliced onto,
/// so `build_session` can recover it from the realized pipeline (the graph module
/// exposes no switch role handle — switching stays engine-owned).
const VIDEO_SWITCH_NAME: &str = "video_switch";

/// Legacy `start.pipeline` aliases the engine has always realized as the
/// test-pattern program, kept working verbatim for existing callers.
const TEST_PATTERN_ALIASES: [&str; 4] = ["", "test", "test_pattern", "generic_test_pattern"];

const ALL_SOURCE_KINDS: [SourceKind; 11] = [
    SourceKind::Camlink,
    SourceKind::Hdmi,
    SourceKind::V4lMjpeg,
    SourceKind::UsbMjpeg,
    SourceKind::LibuvcH264,
    SourceKind::UvcH265,
    SourceKind::RtmpLocalhost,
    SourceKind::SrtPort4000,
    SourceKind::TestPattern,
    SourceKind::Decklink,
    SourceKind::AudioOnly,
];

fn platform_profile(platform: HardwareKind) -> PlatformProfile {
    match platform {
        HardwareKind::Generic => PlatformProfile::Generic,
        HardwareKind::Jetson => PlatformProfile::Jetson,
        HardwareKind::N100 => PlatformProfile::N100,
        HardwareKind::Rk3588 => PlatformProfile::Rk3588,
    }
}

/// The platform's default egress codec when `start.codec` is absent: H.264 on the
/// software `Generic` floor, H.265 on the hardware profiles — the same policy as
/// the HAL `default_encoder()` (Generic overrides to H.264, hardware defaults to
/// H.265).
fn default_video_codec(profile: PlatformProfile) -> VideoCodec {
    match profile {
        PlatformProfile::Generic => VideoCodec::H264,
        _ => VideoCodec::H265,
    }
}

/// Resolve the graph video codec for a `start` request: an explicit wire codec
/// maps 1:1 (`h264`/`h265`), an absent codec falls to the platform default.
fn resolve_video_codec(wire: Option<WireVideoCodec>, profile: PlatformProfile) -> VideoCodec {
    match wire {
        Some(WireVideoCodec::H264) => VideoCodec::H264,
        Some(WireVideoCodec::H265) => VideoCodec::H265,
        None => default_video_codec(profile),
    }
}

/// Reverse-map a wire `pipeline` id onto a [`SourceKind`]. The legacy
/// test-pattern aliases plus the canonical `test_pattern` resolve to
/// [`SourceKind::TestPattern`]; any other id is matched against
/// [`SourceKind::as_str`]. An id matching none is a typed reject — never a silent
/// test-pattern fallback for a garbage id.
fn source_kind_from_pipeline(pipeline: &str) -> Result<SourceKind, EngineError> {
    if TEST_PATTERN_ALIASES.contains(&pipeline) {
        return Ok(SourceKind::TestPattern);
    }
    ALL_SOURCE_KINDS
        .into_iter()
        .find(|kind| kind.as_str() == pipeline)
        .ok_or_else(|| EngineError::ParamsInvalid(format!("unknown pipeline id '{pipeline}'")))
}

/// Resolve wire resolution/framerate overrides into the graph's [`Overrides`]
/// through the single [`config_mapping`] conversion site, surfacing an
/// unrealizable value as [`EngineError::ParamsInvalid`].
fn resolve_overrides(params: &StartParams) -> Result<Overrides, EngineError> {
    let resolution = match params.resolution.as_deref() {
        Some(wire) => Some(config_mapping::resolution_from_wire(wire).map_err(map_params_invalid)?),
        None => None,
    };
    let framerate = match params.framerate {
        Some(fps) => Some(config_mapping::framerate_from_wire(fps).map_err(map_params_invalid)?),
        None => None,
    };
    Ok(Overrides {
        resolution,
        framerate,
        ..Default::default()
    })
}

fn map_params_invalid(err: config_mapping::ParamsInvalid) -> EngineError {
    EngineError::ParamsInvalid(err.to_string())
}

/// The switch-normalized caps every test-pattern leg is reconciled to. Both legs
/// share one caps so a switch never renegotiates the encoder (the ≤2-frame switch
/// contract). Resolution/framerate come from the [`config_mapping`] conversion;
/// absent fields keep the historical [`OUTPUT_CAPS`] default byte-for-byte.
fn leg_output_caps(overrides: &Overrides) -> String {
    if overrides.resolution.is_none() && overrides.framerate.is_none() {
        return OUTPUT_CAPS.to_string();
    }
    let (w, h) = overrides.resolution.map_or((640, 480), Resolution::dims);
    let fraction = overrides.framerate.map_or("30/1", Framerate::fraction);
    format!("video/x-raw,format=I420,width={w},height={h},framerate={fraction}")
}

/// The realized encode resolution/framerate as `active_encode` wire values, using
/// the SAME defaults [`leg_output_caps`] bakes into the leg caps (`640x480` @ `30`
/// when unset) so the reported state matches the realized graph exactly. An
/// explicit override goes through the [`config_mapping`] reverse conversions.
fn resolved_encode_wire(overrides: &Overrides) -> (String, f64) {
    let resolution = overrides
        .resolution
        .map_or_else(|| "640x480".to_string(), config_mapping::resolution_to_wire);
    let framerate = overrides
        .framerate
        .map_or(30.0, config_mapping::framerate_to_wire);
    (resolution, framerate)
}

/// Build a session-bearing streaming `Status` carrying the resolved `active_encode`
/// payload (the reporter-of-record contract, Todo 10). Mirrors
/// [`Event::status_with_profile`] but also reports the realized encode state; a
/// bare heartbeat with no active session keeps using [`Event::status`]
/// (`active_encode: None`).
fn streaming_status(
    active_input: Option<String>,
    active_profile: String,
    active_encode: ActiveEncode,
) -> Event {
    Event::Status {
        seq: 0,
        state: StreamState::Streaming,
        streaming: true,
        active_input,
        active_profile: Some(active_profile),
        buffering: None,
        spooled_bytes: None,
        data_headroom_bytes: None,
        disk_warning: None,
        active_encode: Some(active_encode),
    }
}

/// The encoder's dynamic-bitrate unit, read from the graph builder's named
/// handle: `venc_kbps` ⇒ kbps, `venc_bps` ⇒ bps (the HAL `BitrateProperty`
/// contract — the element name doubles as the unit signal).
fn encoder_bitrate_unit(base: &GraphSpec) -> BitrateUnit {
    let name = base
        .role_index(Role::Encoder)
        .and_then(|i| base.elements[i].name.as_deref());
    match name {
        Some("venc_kbps") => BitrateUnit::KilobitsPerSecond,
        _ => BitrateUnit::BitsPerSecond,
    }
}

/// The encoder's runtime GObject bitrate property name — the *real* element
/// property the bitrate loop `set_property`s each tick, which is NOT universally
/// `"bitrate"`: RK3588's `mpp*` encoders expose it as `bps`
/// (`gst-inspect-1.0 mpph264enc`), while N100/generic use `bitrate`.
/// Resolved from the HAL [`BitrateProperty`](cerastream_hal::BitrateProperty)
/// (the single source of truth), keyed by the active platform + graph codec.
/// Distinct from the element *instance* name (`venc_bps`/`venc_kbps`) that
/// [`encoder_bitrate_unit`] reads.
fn encoder_bitrate_property(platform: HardwareKind, video: VideoCodec) -> &'static str {
    let profile = cerastream_hal::profile(platform);
    let spec = match video {
        VideoCodec::H265 => profile.h265_encoder(),
        VideoCodec::X264 | VideoCodec::H264 => profile.h264_encoder(),
    };
    spec.bitrate.gobject_property
}

fn video_parser_spec(video: VideoCodec) -> ElementSpec {
    match video {
        VideoCodec::X264 | VideoCodec::H264 => {
            ElementSpec::new("h264parse").prop("config-interval", "-1")
        }
        VideoCodec::H265 => ElementSpec::new("h265parse").prop("config-interval", "-1"),
    }
}

/// Assemble the field-driven encode tail: the switcher output feeds the
/// graph-resolved encoder → parser → MPEG-TS mux → program appsink. The encoder
/// element and its rate-control props are taken verbatim from the graph builder
/// (the single encoder authority); only `x264enc` gains `tune=zerolatency`, the
/// live low-latency setting the hand-built terminal always applied.
fn build_encode_tail_spec(base: &GraphSpec, video: VideoCodec) -> Result<GraphSpec, EngineError> {
    let enc_idx = base
        .role_index(Role::Encoder)
        .ok_or_else(|| EngineError::Internal("graph builder produced no encoder".to_string()))?;
    let mut encoder = base.elements[enc_idx].clone();
    if encoder.factory == "x264enc" {
        encoder
            .props
            .push(("tune".to_string(), "zerolatency".to_string()));
    }

    let timeout_ns = DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000;
    let mut switch = ElementSpec::new("fallbackswitch")
        .prop("auto-switch", "false")
        .prop("timeout", timeout_ns.to_string());
    switch.name = Some(VIDEO_SWITCH_NAME.to_string());

    let mut tail = GraphSpec::new();
    let switch_i = tail.push(switch);
    let queue_i = tail.push(ElementSpec::new("queue"));
    let enc_i = tail.push(encoder);
    let parse_i = tail.push(video_parser_spec(video));
    let mux_i = tail.push(
        ElementSpec::new("mpegtsmux")
            .prop("alignment", "7")
            .named("mux", Role::Mux),
    );
    let sink_i = tail.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
    tail.link(switch_i, queue_i);
    tail.link(queue_i, enc_i);
    tail.link(enc_i, parse_i);
    tail.link(parse_i, mux_i);
    tail.link(mux_i, sink_i);
    Ok(tail)
}

/// Map a graph build/realize failure onto an engine error: an unsupported
/// `(platform, codec)` — e.g. Generic + H.265 — is a typed params reject naming
/// the platform and codec (never a silent H.264 stream), every other realize
/// failure is engine-internal.
fn map_graph_error(err: GraphError, profile: PlatformProfile, video: VideoCodec) -> EngineError {
    match err {
        GraphError::UnsupportedSource { .. } | GraphError::Unsupported(_) => {
            EngineError::ParamsInvalid(format!(
                "platform '{}' has no {} encode path",
                profile.as_str(),
                video_codec_label(video)
            ))
        }
        other => EngineError::Internal(format!("graph realize: {other}")),
    }
}

fn video_codec_label(video: VideoCodec) -> &'static str {
    match video {
        VideoCodec::X264 | VideoCodec::H264 => "h264",
        VideoCodec::H265 => "h265",
    }
}

/// The resolved encode inputs for a `start` request: the platform profile, the
/// graph video codec, the wire-derived overrides, and the graph builder's
/// validated test-pattern spec (the encoder authority `build_session` splices its
/// switch legs onto). Pure — no GStreamer — so the field→encoder resolution is
/// unit-testable without hardware.
#[derive(Debug)]
struct ResolvedEncode {
    profile: PlatformProfile,
    video: VideoCodec,
    overrides: Overrides,
    base: GraphSpec,
    intent: CaptureIntent,
}

/// Resolve the field-driven encode graph for a `start` request: reverse-map the
/// pipeline id (typed-reject a garbage id), resolve the codec (explicit or
/// platform default) and the resolution/framerate overrides, then build the
/// graph spec — which validates the `(platform, codec)` path (Generic + H.265 is
/// a typed reject). This todo realizes only the test-pattern legs; Todo 8
/// branches recognized real sources.
fn resolve_session_encode(
    platform: HardwareKind,
    params: &StartParams,
) -> Result<ResolvedEncode, EngineError> {
    let profile = platform_profile(platform);
    let intent = capture_intent_from_pipeline(&params.pipeline)?;
    let video = resolve_video_codec(params.codec, profile);
    let overrides = resolve_overrides(params)?;
    let base = graph::build(
        profile,
        SourceKind::TestPattern,
        EncodeSpec::new(video, AudioCodec::Aac),
        &overrides,
    )
    .map_err(|e| map_graph_error(e, profile, video))?;
    Ok(ResolvedEncode {
        profile,
        video,
        overrides,
        base,
        intent,
    })
}

fn make(factory: &str) -> Result<gst::Element, EngineError> {
    if gst::ElementFactory::find(factory).is_none() {
        return Err(EngineError::Internal(format!(
            "required GStreamer element '{factory}' is not installed"
        )));
    }
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| EngineError::Internal(format!("build '{factory}': {e}")))
}

fn link(from: &gst::Element, to: &gst::Element) -> Result<(), EngineError> {
    from.link(to)
        .map_err(|e| EngineError::Internal(format!("link {} -> {}: {e}", from.name(), to.name())))
}

/// Set the encoder's bitrate, honoring the HAL's per-element unit (`x264enc` reads
/// Kbps; the hardware encoders read bps) and its real GObject property name
/// (`bitrate` for most encoders, `bps` for RK3588's `mpp*` — see
/// [`encoder_bitrate_property`]). Writing a hardcoded `"bitrate"` silently no-ops
/// on `mpph264enc`/`mpph265enc`, which have no such property.
fn set_encoder_bitrate(
    encoder: &gst::Element,
    property: &str,
    unit: BitrateUnit,
    target_kbps: u32,
) {
    let value = match unit {
        BitrateUnit::KilobitsPerSecond => target_kbps,
        BitrateUnit::BitsPerSecond => target_kbps.saturating_mul(1000),
    };
    encoder.set_property(property, value);
}

/// Floor an encoder bitrate so it is never driven to 0: the balancer rounds down
/// to 100 Kbps, so a sub-floor target rounds to 0, and `set_property("bitrate", 0)`
/// stalls x264enc. Honor `min_kbps`, but never below 1 Kbps.
fn floor_bitrate_kbps(target_kbps: u32, min_kbps: u32) -> u32 {
    target_kbps.max(min_kbps).max(1)
}

fn clamp_audio_delay_ms(delay_ms: u32) -> u32 {
    delay_ms.min(cerastream_ipc::constants::AUDIO_DELAY_MAX_MS)
}

/// Apply the A/V-sync audio delay live by shifting the `a_delay` identity's
/// buffer timestamps (`ts-offset`, in nanoseconds). A no-op when the active graph
/// has no audio-delay element (e.g. the generic test-pattern profile).
fn set_audio_delay(pipeline: &gst::Pipeline, delay_ms: u32) {
    if let Some(a_delay) = pipeline.by_name(AUDIO_DELAY_ELEMENT) {
        a_delay.set_property("ts-offset", i64::from(delay_ms) * 1_000_000);
    }
}

/// Signed variant of [`set_audio_delay`] for the start-path `AudioConfig.delay_ms`:
/// a negative `ts-offset` (i64 ns) shifts audio earlier. No-op without an
/// `a_delay` element, same as its sibling.
fn set_audio_delay_signed(pipeline: &gst::Pipeline, delay_ms: i32) {
    if let Some(a_delay) = pipeline.by_name(AUDIO_DELAY_ELEMENT) {
        a_delay.set_property("ts-offset", i64::from(delay_ms) * 1_000_000);
    }
}

fn codec_str(codec: Codec) -> &'static str {
    match codec {
        Codec::H265 => "h265",
        Codec::H264 => "h264",
    }
}

fn bitrate_unit_str(unit: BitrateUnit) -> &'static str {
    match unit {
        BitrateUnit::BitsPerSecond => "bps",
        BitrateUnit::KilobitsPerSecond => "kbps",
    }
}

/// Bridge the config relay protocol onto the transport seam's enum (two distinct
/// crates, identical variant set).
fn map_protocol(protocol: RelayProtocol) -> TransportProtocol {
    match protocol {
        RelayProtocol::Srtla => TransportProtocol::Srtla,
        RelayProtocol::Srt => TransportProtocol::Srt,
        RelayProtocol::Rist => TransportProtocol::Rist,
    }
}

fn map_device(device: &DiscoveredDevice) -> CaptureDevice {
    CaptureDevice {
        input_id: device.id.clone(),
        device_path: device.path.clone().unwrap_or_else(|| device.id.clone()),
        display_name: device.display_name.clone(),
        media_class: match device.kind {
            DeviceKind::Video => MediaClass::Video,
            DeviceKind::Audio => MediaClass::Audio,
        },
        caps: caps_for(&device.caps_entries),
        kind: Some(device_capture_kind(device)),
        alsa_card_id: device.alsa_card_id.clone(),
    }
}

/// The most modes any one device reports in `list-devices`. Bounds the wire
/// payload (and the per-device projection cost) so a broken or pathological
/// device advertising thousands of `VIDIOC_ENUM_FRAMEINTERVALS` combinations can
/// never bloat the response or slow the enumeration of the OTHER devices.
const MAX_CAPS_PER_DEVICE: usize = 64;

/// Project a device's raw per-structure probed modes ([`CapsEntry`], one per
/// advertised media type = one v4l2 `VIDIOC_ENUM_FMT` format) onto the flat
/// `CaptureCap` list `list-devices` returns: ONE cap per real
/// `{media_type × width×height × framerate}` mode — the true
/// `VIDIOC_ENUM_FRAMESIZES` × `VIDIOC_ENUM_FRAMEINTERVALS` cross-product a v4l2
/// node enumerates, which the resolution/framerate-collapsing [`CapsSummary`]
/// cannot reconstruct. Duplicate modes are dropped and the list is bounded by
/// [`MAX_CAPS_PER_DEVICE`]; a device with no probed caps reports `caps: None`.
fn caps_for(entries: &[CapsEntry]) -> Option<Vec<CaptureCap>> {
    let mut caps: Vec<CaptureCap> = Vec::new();
    for entry in entries {
        let media_type = if entry.media_type.is_empty() {
            None
        } else {
            Some(entry.media_type.clone())
        };
        if entry.framerates.is_empty() {
            push_unique_cap(
                &mut caps,
                CaptureCap {
                    width: entry.width,
                    height: entry.height,
                    framerate: None,
                    media_type: media_type.clone(),
                },
            );
        } else {
            for framerate in &entry.framerates {
                push_unique_cap(
                    &mut caps,
                    CaptureCap {
                        width: entry.width,
                        height: entry.height,
                        framerate: Some(framerate.clone()),
                        media_type: media_type.clone(),
                    },
                );
            }
        }
        if caps.len() >= MAX_CAPS_PER_DEVICE {
            caps.truncate(MAX_CAPS_PER_DEVICE);
            break;
        }
    }
    if caps.is_empty() {
        None
    } else {
        Some(caps)
    }
}

/// Append `cap` unless the same mode is already present, dropping a mode a device
/// advertises twice (e.g. surfaced by two GStreamer providers).
fn push_unique_cap(caps: &mut Vec<CaptureCap>, cap: CaptureCap) {
    if !caps.contains(&cap) {
        caps.push(cap);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureFamily {
    UvcH265,
    UvcH264,
    Mjpeg,
    Raw,
}

/// Resolve a device's capture family from its probed [`CapsSummary`], preferring
/// hardware-compressed UVC H.265 → H.264 (least USB bandwidth) → MJPEG → raw(YUY2)
/// — the DYNAMIC format resolution, never a hardcoded per-device map. `None` when
/// the device advertises no usable video media type.
fn capture_family_from_caps(caps: &CapsSummary) -> Option<CaptureFamily> {
    let has = |mt: &str| caps.media_types.iter().any(|m| m == mt);
    if has("video/x-h265") {
        Some(CaptureFamily::UvcH265)
    } else if has("video/x-h264") {
        Some(CaptureFamily::UvcH264)
    } else if has("image/jpeg") {
        Some(CaptureFamily::Mjpeg)
    } else if has("video/x-raw") {
        Some(CaptureFamily::Raw)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureIntent {
    TestPattern,
    Auto,
    Explicit(SourceKind),
}

const AUTO_CAPTURE_ALIASES: [&str; 2] = ["usb", "auto"];

/// Reverse-map a `start.pipeline` id onto a [`CaptureIntent`]: legacy test aliases
/// stay the test program; `usb`/`auto` request auto format resolution; every other
/// id must be a known [`SourceKind`] (a garbage id is a typed reject).
fn capture_intent_from_pipeline(pipeline: &str) -> Result<CaptureIntent, EngineError> {
    if TEST_PATTERN_ALIASES.contains(&pipeline) {
        return Ok(CaptureIntent::TestPattern);
    }
    if AUTO_CAPTURE_ALIASES.contains(&pipeline) {
        return Ok(CaptureIntent::Auto);
    }
    Ok(CaptureIntent::Explicit(source_kind_from_pipeline(
        pipeline,
    )?))
}

/// Resolve the concrete ingest [`InputKind`] for one discovered device under a
/// capture intent (layer A codec-matched): an explicit format-specific intent wins
/// over the probed caps; an `Auto` intent resolves the family from the caps. For a
/// dual-codec `libuvch264src` device the resolved codec PREFERS the one matching
/// the requested output `video` codec so a same-codec path (passthrough or
/// same-codec transcode) is possible instead of a needless cross-codec transcode.
fn resolve_input_kind(
    intent: CaptureIntent,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    match intent {
        CaptureIntent::TestPattern => Err(EngineError::ParamsInvalid(
            "test-pattern intent has no discoverable capture device".to_string(),
        )),
        CaptureIntent::Auto => auto_input_kind(device, overrides, video),
        CaptureIntent::Explicit(source) => explicit_input_kind(source, device, overrides, video),
    }
}

/// Codec-matched capture selection for a dual-codec `libuvch264src` device (layer
/// A): prefer the device format matching the requested OUTPUT `video` codec when
/// the device advertises it, so a same-codec path is possible — output H.265 +
/// device offers H.265 ⇒ capture H.265; output H.264 + device offers H.264 ⇒
/// capture H.264. When the device advertises only ONE compressed codec, that one is
/// used (a genuine cross-codec transcode when it differs from the output). H.265 is
/// preferred as the fallback (least USB bandwidth), matching the auto policy.
fn libuvc_matched_kind(
    video: VideoCodec,
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> InputKind {
    let offers = |mt: &str| device.caps_summary.media_types.iter().any(|m| m == mt);
    let offers_h265 = offers("video/x-h265");
    let offers_h264 = offers("video/x-h264");
    let use_h265 = match video {
        VideoCodec::H265 => offers_h265,
        VideoCodec::X264 | VideoCodec::H264 => !offers_h264 && offers_h265,
    };
    if use_h265 {
        InputKind::UvcH265 {
            index: None,
            resolution: overrides.resolution,
            framerate: overrides.framerate,
        }
    } else {
        InputKind::UvcH264 {
            index: None,
            resolution: overrides.resolution,
            framerate: overrides.framerate,
            profile_high: false,
        }
    }
}

fn explicit_input_kind(
    source: SourceKind,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match source {
        SourceKind::Hdmi => InputKind::HdmiV4l2 {
            device: path.unwrap_or_else(|| device.id.clone()),
        },
        SourceKind::Camlink => InputKind::Camlink { device: path },
        SourceKind::UsbMjpeg | SourceKind::V4lMjpeg => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        // The `libuvch264` source id is the dual-codec UVC camera: pick the capture
        // codec matching the output (layer A), never a fixed H.264.
        SourceKind::LibuvcH264 => libuvc_matched_kind(video, device, overrides),
        SourceKind::UvcH265 => InputKind::UvcH265 {
            index: None,
            resolution,
            framerate,
        },
        SourceKind::RtmpLocalhost => InputKind::RtmpLocalhost,
        SourceKind::SrtPort4000 => InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        },
        SourceKind::TestPattern | SourceKind::AudioOnly | SourceKind::Decklink => {
            return Err(EngineError::ParamsInvalid(format!(
                "pipeline '{}' is not a discoverable video capture family",
                source.as_str()
            )))
        }
    };
    Ok(kind)
}

fn auto_input_kind(
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match capture_family_from_caps(&device.caps_summary) {
        // A compressed UVC family: codec-matched to the output (layer A).
        Some(CaptureFamily::UvcH265 | CaptureFamily::UvcH264) => {
            libuvc_matched_kind(video, device, overrides)
        }
        Some(CaptureFamily::Mjpeg) => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        Some(CaptureFamily::Raw) => InputKind::Camlink { device: path },
        None => {
            return Err(EngineError::ParamsInvalid(format!(
                "device '{}' advertises no usable video capture format",
                device.id
            )))
        }
    };
    Ok(kind)
}

fn input_kind_decoder_codec(kind: &InputKind) -> Option<DecoderCodec> {
    match kind {
        InputKind::UvcH264 { .. } => Some(DecoderCodec::H264),
        InputKind::UvcH265 { .. } => Some(DecoderCodec::H265),
        InputKind::Mjpeg { .. } => Some(DecoderCodec::Mjpeg),
        _ => None,
    }
}

/// The clean incoming-codec token (`"h264"`/`"h265"`/`"mjpeg"`) for a compressed
/// capture leg, from the static [`input_kind_decoder_codec`] mapping. `None` for a
/// raw capture (no decode step), reported as `active_encode.input_codec`.
fn capture_input_codec_token(kind: &InputKind) -> Option<String> {
    input_kind_decoder_codec(kind).map(|codec| decoder_codec_token(codec).to_string())
}

/// Whether a session builds a same-codec passthrough graph or today's transcode
/// graph. A `Passthrough` session stores no encoder, starts no bitrate thread, has
/// no fallbackswitch, and reports `active_encode.passthrough = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionMode {
    Transcode,
    Passthrough,
}

/// A static (pre-probe) passthrough ineligibility reason. Each maps to a
/// machine-stable token the `force` typed start failure names, and the `auto` path
/// logs before resolving to transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassthroughIneligible {
    /// The source is not a compressed UVC capture (raw / MJPEG / network / test).
    NotCompressed,
    /// The capture codec differs from the requested output codec (layer A could
    /// not match — the device does not offer the output codec).
    CrossCodec,
    /// The bitrate overlay is on, so a `textoverlay` must be composited (needs decode).
    OverlayEnabled,
    /// A forced scale/rate change (requested caps ⊄ the device's advertised caps).
    CapsChange,
    /// The MEASURED keyframe cadence exceeds 2 s (`gop-too-long`).
    GopTooLong,
    /// The GOP preflight could not be run/observed (`gop-unknown`).
    GopUnknown,
}

impl PassthroughIneligible {
    /// The machine-stable reason token CeraUI switches on.
    fn reason(self) -> &'static str {
        match self {
            PassthroughIneligible::NotCompressed => "not-compressed",
            PassthroughIneligible::CrossCodec => "cross-codec",
            PassthroughIneligible::OverlayEnabled => "overlay-enabled",
            PassthroughIneligible::CapsChange => "caps-change",
            PassthroughIneligible::GopTooLong => "gop-too-long",
            PassthroughIneligible::GopUnknown => "gop-unknown",
        }
    }
}

/// The outcome of the bounded GOP preflight probe. `duration_ms` is the wall-clock
/// the probe spent observing the capture, recorded in `active_encode.gop_probe_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GopProbe {
    /// Observed keyframe interval ≤ 2 s with in-band parameter sets — passthrough OK.
    Eligible { duration_ms: u64 },
    /// Observed keyframe interval > 2 s (`gop-too-long`).
    Ineligible { duration_ms: u64 },
    /// Could not observe a cadence (build/timeout/error) — `gop-unknown`, fail-closed.
    Unknown { duration_ms: u64 },
}

/// The resolved passthrough decision (layer C). Either build a passthrough graph
/// for the compressed capture `kind`, or build today's transcode graph — carrying
/// the GOP-probe telemetry (`active_encode.gop_probe_outcome` / `gop_probe_ms`) and
/// a human `log_reason` the engine prints. A `force`-ineligible case is NOT here —
/// it is an `Err(PassthroughIneligible)` from [`decide_passthrough`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PassthroughDecision {
    Passthrough {
        kind: InputKind,
        gop_probe_ms: u64,
    },
    Transcode {
        gop_probe_outcome: &'static str,
        gop_probe_ms: Option<u64>,
        log_reason: &'static str,
    },
}

/// Resolve the passthrough decision from the mode × adaptive × static-eligibility ×
/// GOP-probe matrix (layer C). PURE: the caller injects `static_result` (the static
/// gates) and a `probe` closure (run only when a probe could change the outcome), so
/// the whole matrix is unit-testable without hardware.
///
/// - `off` ⇒ transcode, probe NOT run.
/// - `auto`: static-ineligible ⇒ transcode (logged); adaptive active ⇒ transcode
///   (probe NOT run); else probe — eligible ⇒ passthrough, ineligible/unknown ⇒
///   transcode (logged with the GOP outcome).
/// - `force`: static-ineligible ⇒ `Err(reason)` (typed start failure); else probe —
///   eligible ⇒ passthrough, ineligible ⇒ `Err(GopTooLong)`, unknown ⇒
///   `Err(GopUnknown)`. `force` NEVER silently transcodes.
fn decide_passthrough(
    mode: VideoPassthrough,
    adaptive_active: bool,
    static_result: Result<InputKind, PassthroughIneligible>,
    probe: impl FnOnce() -> GopProbe,
) -> Result<PassthroughDecision, PassthroughIneligible> {
    let transcode = |outcome: &'static str, ms: Option<u64>, why: &'static str| {
        Ok(PassthroughDecision::Transcode {
            gop_probe_outcome: outcome,
            gop_probe_ms: ms,
            log_reason: why,
        })
    };
    match mode {
        VideoPassthrough::Off => transcode("skipped", None, "passthrough-off"),
        VideoPassthrough::Auto => match static_result {
            Err(reason) => transcode("skipped", None, reason.reason()),
            Ok(_) if adaptive_active => transcode("skipped", None, "adaptive-active"),
            Ok(kind) => match probe() {
                GopProbe::Eligible { duration_ms } => Ok(PassthroughDecision::Passthrough {
                    kind,
                    gop_probe_ms: duration_ms,
                }),
                GopProbe::Ineligible { duration_ms } => {
                    transcode("ineligible", Some(duration_ms), "gop-too-long")
                }
                GopProbe::Unknown { duration_ms } => {
                    transcode("unknown", Some(duration_ms), "gop-unknown")
                }
            },
        },
        VideoPassthrough::Force => {
            let kind = static_result?;
            match probe() {
                GopProbe::Eligible { duration_ms } => Ok(PassthroughDecision::Passthrough {
                    kind,
                    gop_probe_ms: duration_ms,
                }),
                GopProbe::Ineligible { .. } => Err(PassthroughIneligible::GopTooLong),
                GopProbe::Unknown { .. } => Err(PassthroughIneligible::GopUnknown),
            }
        }
    }
}

/// The GStreamer media type a compressed capture `kind` delivers pre-decode, used
/// for the same-codec and caps-subset passthrough gates.
fn passthrough_media_type(kind: &InputKind) -> Option<&'static str> {
    match kind {
        InputKind::UvcH264 { .. } => Some("video/x-h264"),
        InputKind::UvcH265 { .. } => Some("video/x-h265"),
        _ => None,
    }
}

/// Whether the device can produce the requested (resolution, framerate) NATIVELY
/// for `media_type` — the "requested caps ⊆ device caps" gate. A `None` override is
/// unconstrained (native, no forced scale/rate change). When an override is set but
/// the device advertises no matching per-mode cap entry, the requested caps are NOT
/// a subset ⇒ ineligible (fail-closed toward transcode).
fn device_offers_requested_caps(
    device: &DiscoveredDevice,
    media_type: &str,
    overrides: &Overrides,
) -> bool {
    let want_res = overrides.resolution.map(Resolution::dims);
    let want_fps = overrides.framerate.map(|f| f.fraction());
    if want_res.is_none() && want_fps.is_none() {
        return true;
    }
    device.caps_entries.iter().any(|e| {
        e.media_type == media_type
            && want_res.is_none_or(|(w, h)| e.width == Some(w) && e.height == Some(h))
            && want_fps.is_none_or(|f| e.framerates.iter().any(|fr| fr == f))
    })
}

/// The static (pre-probe) passthrough gates for a resolved capture (layer C). Every
/// gate must hold for a probe to follow: a compressed UVC `kind`, same codec as the
/// output, overlay disabled, and requested caps ⊆ the device's advertised caps.
/// Returns the compressed `kind` on success, or the first failed gate's reason.
fn static_passthrough_eligibility(
    kind: Option<&InputKind>,
    device: Option<&DiscoveredDevice>,
    video: VideoCodec,
    overlay: bool,
    overrides: &Overrides,
) -> Result<InputKind, PassthroughIneligible> {
    let kind = kind.ok_or(PassthroughIneligible::NotCompressed)?;
    let media_type = passthrough_media_type(kind).ok_or(PassthroughIneligible::NotCompressed)?;
    let same_codec = match kind {
        InputKind::UvcH264 { .. } => matches!(video, VideoCodec::H264 | VideoCodec::X264),
        InputKind::UvcH265 { .. } => video == VideoCodec::H265,
        _ => false,
    };
    if !same_codec {
        return Err(PassthroughIneligible::CrossCodec);
    }
    if overlay {
        return Err(PassthroughIneligible::OverlayEnabled);
    }
    match device {
        Some(dev) if !device_offers_requested_caps(dev, media_type, overrides) => {
            Err(PassthroughIneligible::CapsChange)
        }
        None if overrides.resolution.is_some() || overrides.framerate.is_some() => {
            Err(PassthroughIneligible::CapsChange)
        }
        _ => Ok(kind.clone()),
    }
}

fn decoder_codec_token(codec: DecoderCodec) -> &'static str {
    match codec {
        DecoderCodec::H264 => "h264",
        DecoderCodec::H265 => "h265",
        DecoderCodec::Mjpeg => "mjpeg",
    }
}

/// The passthrough GOP-preflight bound: the probe observes the capture for at most
/// this long, and a keyframe interval up to this is ELIGIBLE. Static `list-devices`
/// caps carry only media type/size/framerate, so keyframe cadence CANNOT be read
/// from caps — it must be MEASURED, fail-closed (`gop-unknown` on any doubt).
const GOP_PROBE_MAX: Duration = Duration::from_secs(4);
const GOP_ELIGIBLE_MAX_INTERVAL_MS: u128 = 2000;

/// Run the bounded, parse-only GOP preflight probe for a compressed UVC capture:
/// build `source → h26xparse(config-interval=-1) → appsink`, pull access units for
/// up to [`GOP_PROBE_MAX`], record keyframe (non-`DELTA_UNIT`) timestamps, and
/// classify. ELIGIBLE when ≥2 keyframes were seen and the widest gap ≤ 2 s;
/// INELIGIBLE (`gop-too-long`) when keyframes are too sparse; UNKNOWN
/// (`gop-unknown`) on any build/timeout/no-keyframe outcome — never a silent pass.
fn probe_gop(kind: &InputKind) -> GopProbe {
    let started = Instant::now();
    let unknown = |started: Instant| GopProbe::Unknown {
        duration_ms: started.elapsed().as_millis() as u64,
    };

    let parser = match kind {
        InputKind::UvcH264 { .. } => "h264parse",
        InputKind::UvcH265 { .. } => "h265parse",
        _ => return unknown(started),
    };

    let source = SourceSpec::build(kind.clone());
    let mut probe = GraphSpec::new();
    let taps = source.push_into(&mut probe);
    let (tap_idx, tap_pad) = match &taps.video {
        Some(t) => (t.element, t.pad.clone()),
        None => (0, None),
    };
    let parse_idx = probe.push(ElementSpec::new(parser).prop("config-interval", "-1"));
    probe.link_pad(tap_idx, tap_pad.as_deref(), parse_idx, None);
    let sink_idx = probe.push(
        ElementSpec::new("appsink")
            .prop("sync", "false")
            .prop("max-buffers", "16")
            .prop("drop", "false")
            .named("gop_probe_sink", Role::ProgramSink),
    );
    probe.link(parse_idx, sink_idx);

    let Ok(realized) = RealizedGraph::realize(&probe) else {
        return unknown(started);
    };
    let pipeline = realized.pipeline().clone();
    let Some(sink_el) = realized.program_sink().map(|h| h.element().clone()) else {
        return unknown(started);
    };
    drop(realized);
    let Ok(appsink) = sink_el.dynamic_cast::<gst_app::AppSink>() else {
        return unknown(started);
    };

    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return unknown(started);
    }

    let mut keyframe_ns: Vec<u64> = Vec::new();
    let mut seen_any = false;
    while started.elapsed() < GOP_PROBE_MAX {
        let remaining = GOP_PROBE_MAX.saturating_sub(started.elapsed());
        let timeout = gst::ClockTime::from_mseconds(remaining.as_millis().min(500) as u64);
        match appsink.try_pull_sample(timeout) {
            Some(sample) => {
                seen_any = true;
                if let Some(buffer) = sample.buffer() {
                    let is_keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    if is_keyframe {
                        if let Some(pts) = buffer.pts() {
                            keyframe_ns.push(pts.nseconds());
                        }
                    }
                }
                if keyframe_ns.len() >= 3 {
                    break;
                }
            }
            None => {
                if appsink.is_eos() {
                    break;
                }
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);

    let duration_ms = started.elapsed().as_millis() as u64;
    classify_gop(&keyframe_ns, seen_any, duration_ms)
}

/// Classify observed keyframe timestamps into a [`GopProbe`] (pure, so the cadence
/// decision is unit-testable without a live pipeline). Needs ≥2 keyframes to
/// measure an interval; the widest gap decides eligible (≤2 s) vs `gop-too-long`.
fn classify_gop(keyframe_ns: &[u64], seen_any: bool, duration_ms: u64) -> GopProbe {
    if keyframe_ns.len() < 2 {
        // Fewer than two keyframes: if we observed frames but no cadence within the
        // window, the GOP is longer than the probe (too long); if we saw nothing at
        // all it is genuinely unknown (build/negotiation gap).
        return if seen_any && duration_ms >= GOP_PROBE_MAX.as_millis() as u64 {
            GopProbe::Ineligible { duration_ms }
        } else {
            GopProbe::Unknown { duration_ms }
        };
    }
    let mut widest_gap_ms: u128 = 0;
    for pair in keyframe_ns.windows(2) {
        let gap_ns = pair[1].saturating_sub(pair[0]);
        widest_gap_ms = widest_gap_ms.max(u128::from(gap_ns) / 1_000_000);
    }
    if widest_gap_ms <= GOP_ELIGIBLE_MAX_INTERVAL_MS {
        GopProbe::Eligible { duration_ms }
    } else {
        GopProbe::Ineligible { duration_ms }
    }
}

/// The clean incoming-codec token for a network leg's PRE-DECODE caps — the
/// encoded media type a demuxer exposes before any decode step (RTMP `flvdemux`
/// video pad; SRT `decodebin` autoplug caps). `None` for a raw or unrecognised
/// structure, so the raw-pad path (already-decoded `video/x-raw`) is never
/// mistaken for a codec. Reported as `active_encode.input_codec`.
fn network_input_codec_token(caps: &gst::Caps) -> Option<String> {
    let name = caps.structure(0)?.name();
    if name.starts_with("video/x-h264") {
        return Some("h264".to_string());
    }
    if name.starts_with("video/x-h265") {
        return Some("h265".to_string());
    }
    if name.starts_with("image/jpeg") || name.starts_with("video/mjpeg") {
        return Some("mjpeg".to_string());
    }
    None
}

/// Session-scoped resolver for a NETWORK leg's incoming (pre-decode) codec.
///
/// A network demux exposes its encoded media type only once the remote publisher
/// connects — possibly AFTER the initial streaming status was already published
/// (`splice_network_leg` only links pads; nothing re-publishes on its own). This
/// cell lets the demux pad handler (a GStreamer streaming thread with no engine
/// handle) record the token ONCE into the shared session-level `input_codec` and
/// publish exactly ONE fresh streaming status carrying it — self-repairing the
/// late-resolution gap. Later status ticks read the same shared slot.
struct NetworkCodecCell {
    input_codec: Arc<Mutex<Option<String>>>,
    published: AtomicBool,
    bus: Option<EventBus>,
    active_input: Option<String>,
    active_profile: String,
    encode: ActiveEncode,
}

impl NetworkCodecCell {
    fn new(
        input_codec: Arc<Mutex<Option<String>>>,
        bus: Option<EventBus>,
        active_input: Option<String>,
        active_profile: String,
        encode: ActiveEncode,
    ) -> Self {
        Self {
            input_codec,
            published: AtomicBool::new(false),
            bus,
            active_input,
            active_profile,
            encode,
        }
    }

    /// Record `token` as the session's incoming codec and, on the FIRST
    /// resolution, publish exactly one fresh streaming status carrying it.
    /// Idempotent — a later pad is a no-op once the slot is set.
    fn resolve(&self, token: String) {
        {
            let mut slot = self.input_codec.lock();
            if slot.is_some() {
                return;
            }
            *slot = Some(token.clone());
        }
        if self.published.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(bus) = self.bus.as_ref() {
            let mut encode = self.encode.clone();
            encode.input_codec = Some(token);
            bus.publish(streaming_status(
                self.active_input.clone(),
                self.active_profile.clone(),
                encode,
            ));
        }
    }
}

/// Enumerate the GStreamer registry for decoder factories that can sink `codec`,
/// classifying hardware/software by klass metadata and recording rank — the
/// detection input [`select_decoder`] ranks. Runs only while building a real
/// compressed-capture leg (a device-less CI host never reaches it).
fn detect_decoders(codec: DecoderCodec) -> Vec<DetectedDecoder> {
    let Ok(caps) = gst::Caps::from_str(codec.sink_caps()) else {
        return Vec::new();
    };
    gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::MARGINAL)
        .into_iter()
        .filter(|factory| factory.can_sink_any_caps(&caps))
        .map(|factory| {
            let class = if factory.klass().contains("Hardware") {
                DecoderClass::Hardware
            } else {
                DecoderClass::Software
            };
            DetectedDecoder::new(factory.name().to_string(), class, i32::from(factory.rank()))
        })
        .collect()
}

fn resolve_leg_decoder(
    kind: &InputKind,
    platform: HardwareKind,
) -> Result<Option<String>, EngineError> {
    let Some(codec) = input_kind_decoder_codec(kind) else {
        return Ok(None);
    };
    let detected = detect_decoders(codec);
    let spec = select_decoder(codec, &detected, platform)
        .map_err(|e| EngineError::Internal(format!("decoder selection for {}: {e}", kind.tag())))?;
    Ok(Some(spec.element))
}

fn build_capture_leg_spec(
    kind: &InputKind,
    out_caps: &str,
    platform: HardwareKind,
) -> Result<GraphSpec, EngineError> {
    let source = SourceSpec::build(kind.clone());
    let decoder = resolve_leg_decoder(kind, platform)?;
    Ok(graph::build_capture_leg(
        &source,
        decoder.as_deref(),
        out_caps,
    ))
}

/// Realize a linear capture-leg spec into `pipeline` and link its tail into a fresh
/// `fallbackswitch` sink pad (priority `index`). Rejects a spec carrying a
/// named/dynamic pad — the discoverable capture families are all static chains.
fn realize_capture_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    leg: &GraphSpec,
    index: usize,
) -> Result<gst::Pad, EngineError> {
    let mut elements: Vec<gst::Element> = Vec::with_capacity(leg.elements.len());
    for spec in &leg.elements {
        let element = make(&spec.factory)?;
        for (key, value) in &spec.props {
            if key == "caps" {
                let parsed = gst::Caps::from_str(value)
                    .map_err(|e| EngineError::Internal(format!("leg caps '{value}': {e}")))?;
                element.set_property("caps", &parsed);
            } else {
                element.set_property_from_str(key, value);
            }
        }
        pipeline
            .add(&element)
            .map_err(|e| EngineError::Internal(format!("add capture leg element: {e}")))?;
        elements.push(element);
    }
    for edge in &leg.links {
        if edge.from_pad.is_some() || edge.to_pad.is_some() {
            return Err(EngineError::Internal(
                "capture leg spec carries a named/dynamic pad link".to_string(),
            ));
        }
        let from = elements.get(edge.from).ok_or_else(|| {
            EngineError::Internal(format!("capture leg link from {} out of range", edge.from))
        })?;
        let to = elements.get(edge.to).ok_or_else(|| {
            EngineError::Internal(format!("capture leg link to {} out of range", edge.to))
        })?;
        link(from, to)?;
    }
    let tail = elements
        .last()
        .ok_or_else(|| EngineError::Internal("empty capture leg spec".to_string()))?;
    let sink_pad = switch.request_pad_simple("sink_%u").ok_or_else(|| {
        EngineError::Internal("fallbackswitch denied a capture sink pad".to_string())
    })?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    let tail_src = tail
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("capture leg tail has no src pad".to_string()))?;
    tail_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link capture leg into switch: {e}")))?;
    Ok(sink_pad)
}

struct CaptureLegBuild<'a> {
    out_caps: &'a str,
    intent: CaptureIntent,
    overrides: &'a Overrides,
    platform: HardwareKind,
    /// The requested output codec, so the capture codec is codec-matched (layer A).
    video: VideoCodec,
}

/// Resolve, build, and splice one device's capture leg onto the switch. The leg id
/// the caller records is the device id — the SAME id `list-devices` advertises and
/// `switch-input`/`start.input_id` accept (single namespace).
fn splice_capture_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
    index: usize,
) -> Result<gst::Pad, EngineError> {
    let kind = resolve_input_kind(build.intent, device, build.overrides, build.video)?;
    let leg = build_capture_leg_spec(&kind, build.out_caps, build.platform)?;
    realize_capture_leg(pipeline, switch, &leg, index)
}

/// The network ingest source of a capture intent, if any: rtmp/srt map to their
/// [`InputKind`] (and the [`SourceKind`] that names the leg); every other intent
/// is `None` (handled by the hardware/test-pattern path).
fn network_leg(intent: CaptureIntent) -> Option<(SourceKind, InputKind)> {
    match intent {
        CaptureIntent::Explicit(kind @ SourceKind::RtmpLocalhost) => {
            Some((kind, InputKind::RtmpLocalhost))
        }
        CaptureIntent::Explicit(kind @ SourceKind::SrtPort4000) => Some((
            kind,
            InputKind::SrtIngest {
                port: SRT_INGEST_DEFAULT_PORT,
            },
        )),
        _ => None,
    }
}

/// Whether to route a network source's embedded audio into the program mux — the
/// resolved [`AudioPlan::NetworkEmbedded`] case (network ingest + `default`/omitted
/// mode + no configured device). An explicit device routes the ALSA leg; `none`
/// suppresses audio entirely.
fn network_embedded_audio_enabled(kind: &InputKind, audio: Option<&AudioConfig>) -> bool {
    let is_network = matches!(kind, InputKind::RtmpLocalhost | InputKind::SrtIngest { .. });
    matches!(
        resolve_audio_plan(
            audio.and_then(|a| a.mode),
            audio.and_then(|a| a.device.as_deref()),
            is_network,
        ),
        Ok(AudioPlan::NetworkEmbedded)
    )
}

/// The engine-default audio encode chain for a network embedded-audio branch: the
/// codec's encoder + parser factories, resolved through the same
/// [`graph::builder::audio_encoder_element`] authority the ALSA path uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NetworkAudioBranch {
    encoder: &'static str,
    parser: &'static str,
}

fn resolve_network_audio_branch(audio: Option<&AudioConfig>) -> NetworkAudioBranch {
    let codec = resolve_audio_codec(audio.and_then(|a| a.codec.as_deref()));
    NetworkAudioBranch {
        encoder: graph::builder::audio_encoder_element(codec, false),
        parser: match codec {
            AudioCodec::Opus => "opusparse",
            AudioCodec::Aac => "aacparse",
        },
    }
}

/// Media kind of a demuxer src pad, classified by pad name (flvdemux `video`/
/// `audio`) then by caps (decodebin's caps-typed `src_%u`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkMedia {
    Video,
    Audio,
    Unknown,
}

fn network_pad_media(pad: &gst::Pad) -> NetworkMedia {
    let name = pad.name();
    if name.starts_with("video") {
        return NetworkMedia::Video;
    }
    if name.starts_with("audio") {
        return NetworkMedia::Audio;
    }
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    match caps.structure(0).map(gst::structure::StructureRef::name) {
        Some(n) if n.starts_with("video/") => NetworkMedia::Video,
        Some(n) if n.starts_with("audio/") => NetworkMedia::Audio,
        _ => NetworkMedia::Unknown,
    }
}

/// Whether the first structure of `caps` is a raw (already-decoded) media type.
fn caps_is_raw(caps: &gst::Caps) -> bool {
    caps.structure(0).is_some_and(|s| {
        let name = s.name();
        name.starts_with("video/x-raw") || name.starts_with("audio/x-raw")
    })
}

/// Build the source + demuxer head for a network ingest kind, mirroring
/// [`SourceSpec`]'s rtmp (`rtmpsrc ! flvdemux`) and srt (`srtsrc ! decodebin`) legs.
/// The SRT leg is an `srtsrc` CALLER pulling the pinned loopback MediaMTX URI —
/// `auto-reconnect` on and `wait-for-connection` off so a down/absent publisher
/// never blocks PLAYING; `decodebin` demuxes the muxed MPEG-TS so embedded audio
/// survives into the program mux.
fn network_source_elements(kind: &InputKind) -> Result<(gst::Element, gst::Element), EngineError> {
    match kind {
        InputKind::RtmpLocalhost => {
            let src = make("rtmpsrc")?;
            src.set_property_from_str("location", "rtmp://127.0.0.1/publish/live");
            Ok((src, make("flvdemux")?))
        }
        InputKind::SrtIngest { port } => {
            let src = make("srtsrc")?;
            src.set_property_from_str("uri", &srt_ingest_uri(*port));
            src.set_property_from_str("mode", "caller");
            src.set_property_from_str("auto-reconnect", "true");
            src.set_property_from_str("wait-for-connection", "false");
            Ok((src, make("decodebin")?))
        }
        _ => Err(EngineError::Internal(
            "network_source_elements called with a non-network kind".to_string(),
        )),
    }
}

/// Pre-build the network video branch into a fresh `fallbackswitch` sink pad
/// (`videoconvert → videoscale → videorate → capsfilter → queue`), returning the
/// branch head's sink pad (where the demux video pad links, after a decode step
/// when compressed) and the switch sink pad (the leg id).
fn build_network_video_branch(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: &gst::Caps,
    index: usize,
) -> Result<(gst::Pad, gst::Pad), EngineError> {
    let convert = make("videoconvert")?;
    let scale = make("videoscale")?;
    let rate = make("videorate")?;
    let capsfilter = make("capsfilter")?;
    capsfilter.set_property("caps", caps);
    let queue = make("queue")?;

    for e in [&convert, &scale, &rate, &capsfilter, &queue] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add network video element: {err}")))?;
    }
    link(&convert, &scale)?;
    link(&scale, &rate)?;
    link(&rate, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch.request_pad_simple("sink_%u").ok_or_else(|| {
        EngineError::Internal("fallbackswitch denied a network video sink pad".to_string())
    })?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("network video queue has no src pad".to_string()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link network video into switch: {e}")))?;

    let head_sink = convert
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("videoconvert has no sink pad".to_string()))?;
    Ok((head_sink, sink_pad))
}

/// Splice the embedded-audio encode chain into the program mux when a network
/// source's audio pad appears: `(decode when compressed →) audioconvert →
/// audioresample → capsfilter → encoder → parser → mpegtsmux.sink_%d`. Built
/// lazily on pad-added so a video-only publish never leaves the mux a stalled,
/// buffer-less audio request pad. Returns the mux request sink pad.
fn attach_embedded_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    branch: &NetworkAudioBranch,
    src_pad: &gst::Pad,
) -> Result<gst::Pad, EngineError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter.set_property("caps", &caps);
    let encoder = make(branch.encoder)?;
    let parser = make(branch.parser)?;

    for e in [&convert, &resample, &capsfilter, &encoder, &parser] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add embedded audio element: {err}")))?;
        e.sync_state_with_parent()
            .map_err(|err| EngineError::Internal(format!("sync embedded audio element: {err}")))?;
    }
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &encoder)?;
    link(&encoder, &parser)?;

    let mux_sink = mux.request_pad_simple("sink_%d").ok_or_else(|| {
        EngineError::Internal("mpegtsmux denied an embedded audio sink pad".to_string())
    })?;
    let parser_src = parser
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio parser has no src pad".to_string()))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| EngineError::Internal(format!("link embedded audio into mux: {e}")))?;

    let head_sink = convert
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("audioconvert has no sink pad".to_string()))?;
    link_dynamic_source_pad(pipeline, src_pad, &head_sink)?;
    Ok(mux_sink)
}

/// Link a dynamic demuxer src `pad` into `dest` (a branch head sink pad),
/// inserting a `decodebin` decode step first when the pad carries a compressed
/// format (flvdemux audio/video pads); a raw pad (srt's `decodebin` already
/// decoded) links straight through.
fn link_dynamic_source_pad(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    dest: &gst::Pad,
) -> Result<(), EngineError> {
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    if caps_is_raw(&caps) {
        pad.link(dest)
            .map_err(|e| EngineError::Internal(format!("link raw source pad: {e}")))?;
        return Ok(());
    }
    let decode = make("decodebin")?;
    pipeline
        .add(&decode)
        .map_err(|e| EngineError::Internal(format!("add audio decodebin: {e}")))?;
    decode
        .sync_state_with_parent()
        .map_err(|e| EngineError::Internal(format!("sync audio decodebin: {e}")))?;
    let decode_sink = decode
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("decodebin has no sink pad".to_string()))?;
    pad.link(&decode_sink)
        .map_err(|e| EngineError::Internal(format!("link compressed source pad: {e}")))?;
    let dest = dest.clone();
    decode.connect_pad_added(move |_, decoded| {
        let _ = decoded.link(&dest);
    });
    Ok(())
}

/// Realize a network ingest source (rtmp/srt) onto the program pipeline: add the
/// source + demuxer, pre-build the video branch into a fresh switch sink pad, and
/// install a demuxer `pad-added` handler routing the dynamic video pad into that
/// branch and — in embedded-audio mode — the dynamic audio pad into a lazily-built
/// encode chain terminating in an `mpegtsmux` request pad. Returns the switch sink
/// pad (the leg's id pad). The handler weak-holds the pipeline so the closure never
/// forms a parent-child reference cycle with it.
#[allow(clippy::too_many_arguments)]
fn splice_network_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    mux: &gst::Element,
    kind: &InputKind,
    caps: &gst::Caps,
    index: usize,
    audio: Option<NetworkAudioBranch>,
    codec_cell: Option<Arc<NetworkCodecCell>>,
) -> Result<gst::Pad, EngineError> {
    let (source, demux) = network_source_elements(kind)?;
    for e in [&source, &demux] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add network source element: {err}")))?;
    }
    link(&source, &demux)?;

    // SRT ingest demuxes through `decodebin`, whose pad-added exposes DECODED (raw)
    // pads — the encoded media type is invisible there. Capture it PRE-DECODE via
    // decodebin's `autoplug-continue`, so `input_codec` is the true incoming codec.
    if let Some(cell) = codec_cell.as_ref() {
        if matches!(kind, InputKind::SrtIngest { .. }) {
            install_predecode_codec_sniffer(&demux, cell);
        }
    }

    let (video_head, switch_pad) = build_network_video_branch(pipeline, switch, caps, index)?;

    let pipeline_weak = pipeline.downgrade();
    let mux = mux.clone();
    demux.connect_pad_added(move |_demux, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        match network_pad_media(pad) {
            NetworkMedia::Video => {
                // RTMP `flvdemux` exposes the ENCODED video pad directly, so its
                // caps ARE the pre-decode codec — record it here. An SRT raw pad
                // yields None (handled by the autoplug sniffer installed above).
                if let Some(cell) = codec_cell.as_ref() {
                    let pad_caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                    if let Some(token) = network_input_codec_token(&pad_caps) {
                        cell.resolve(token);
                    }
                }
                if let Err(e) = link_dynamic_source_pad(&pipeline, pad, &video_head) {
                    eprintln!("network video pad link failed: {e}");
                }
            }
            NetworkMedia::Audio => {
                if let Some(branch) = audio.as_ref() {
                    if let Err(e) = attach_embedded_audio(&pipeline, &mux, branch, pad) {
                        eprintln!("embedded audio pad link failed: {e}");
                    }
                }
            }
            NetworkMedia::Unknown => {}
        }
    });

    Ok(switch_pad)
}

/// Hook `decodebin`'s `autoplug-continue` to capture the PRE-DECODE encoded media
/// type of an SRT ingest (decodebin's pad-added exposes only raw pads). The signal
/// fires with each candidate pad's caps as decodebin autoplugs the chain; the first
/// encoded token resolves the cell. Always returns `true` so autoplugging is
/// unchanged.
fn install_predecode_codec_sniffer(demux: &gst::Element, cell: &Arc<NetworkCodecCell>) {
    let cell = Arc::clone(cell);
    demux.connect("autoplug-continue", false, move |args| {
        if let Some(caps) = args.get(2).and_then(|v| v.get::<gst::Caps>().ok()) {
            if let Some(token) = network_input_codec_token(&caps) {
                cell.resolve(token);
            }
        }
        Some(true.to_value())
    });
}

fn capture_video_devices(registry: &DeviceRegistry) -> Vec<DiscoveredDevice> {
    registry
        .list()
        .into_iter()
        .filter(|d| d.kind == DeviceKind::Video)
        .cloned()
        .collect()
}

/// The engine's typed capture-device family for the wire `kind` field. A raw video
/// device is `Hdmi` ONLY when its kernel driver marks HDMI-RX, else `Camlink` —
/// never trust the display name (a USB "HDMI to USB-C" dongle carries HDMI in its
/// NAME but is a USB capture).
fn device_capture_kind(device: &DiscoveredDevice) -> CaptureDeviceKind {
    if device.kind == DeviceKind::Audio {
        return CaptureDeviceKind::Audio;
    }
    match capture_family_from_caps(&device.caps_summary) {
        Some(CaptureFamily::UvcH265) => CaptureDeviceKind::UvcH265,
        Some(CaptureFamily::UvcH264) => CaptureDeviceKind::UvcH264,
        Some(CaptureFamily::Mjpeg) => CaptureDeviceKind::Mjpeg,
        Some(CaptureFamily::Raw) | None => {
            if driver_is_hdmi_rx(device) {
                CaptureDeviceKind::Hdmi
            } else {
                CaptureDeviceKind::Camlink
            }
        }
    }
}

fn driver_is_hdmi_rx(device: &DiscoveredDevice) -> bool {
    device.platform_hints.driver.as_deref().is_some_and(|d| {
        let d = d.to_ascii_lowercase();
        d.contains("hdmirx") || d.contains("hdmi_rx") || d.contains("rk_hdmi")
    })
}

/// One measured manual switch: the inter-buffer gap at the `fallbackswitch` src
/// pad between the last pre-switch buffer and the first post-switch buffer.
#[derive(Default)]
struct SwitchMetrics {
    last_buffer: Option<Instant>,
    pending: Option<(String, Instant)>,
    last_gap_ms: Option<f64>,
}

struct Leg {
    id: String,
    sink_pad: gst::Pad,
}

/// A live, streaming session: pipeline + transport + control threads.
struct Session {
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

/// Builds a fresh standalone idle-preview pipeline (Todo 58) for a specific applied
/// capture-device id — realized, publisher-attached, and PLAYING — or a typed
/// failure the director surfaces to the client. Set once in
/// `set_preview_publisher` (which is when the publisher becomes known).
type IdlePreviewBuilder = Box<dyn Fn(&str) -> IdleBuildOutcome + Send + Sync>;

/// The result of one idle-pipeline build attempt for a resolved applied device id.
enum IdleBuildOutcome {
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
enum CaptureLeaseError {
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
struct SharedPreviewLeg {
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
    fn set_idle_builder(&self, builder: IdlePreviewBuilder) {
        self.state.lock().builder = Some(builder);
    }

    /// A stream session is about to open the capture device: mark session mode and
    /// tear down any idle pipeline with a BOUNDED join so the device is provably
    /// free before the program graph opens it. On a join timeout the device may not
    /// be released, so we FAIL CLOSED — the caller aborts the start rather than
    /// racing into a probable V4L2 `EBUSY` (Todo 10 items 2 + 6). `session_active`
    /// is set under the lock first (blocking any concurrent idle rebuild), then the
    /// lock is released for the possibly-blocking NULL join.
    fn enter_session(&self) -> Result<(), CaptureLeaseError> {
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
    fn enter_passthrough(&self) {
        self.state.lock().passthrough_active = true;
    }

    /// Install the realized session leg, applying the current desired-active state
    /// (so an already-connected consumer resumes the instant the session starts).
    fn install(&self, mut leg: PreviewLeg) {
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
    fn leave_session(&self) {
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
    fn desired_active(&self) -> bool {
        self.state.lock().active
    }

    #[cfg(test)]
    fn has_leg(&self) -> bool {
        self.state.lock().leg.is_some()
    }

    #[cfg(test)]
    fn session_active(&self) -> bool {
        self.state.lock().session_active
    }

    #[cfg(test)]
    fn has_idle(&self) -> bool {
        self.state.lock().idle.is_some()
    }

    #[cfg(test)]
    fn last_failure(&self) -> Option<PreviewSourceFailure> {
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
            liveness_heartbeat_ms: AtomicU64::new(0),
            lifecycle: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_session_factory: Mutex::new(None),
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

    fn publish(&self, event: Event) {
        if let Some(bus) = self.bus.get() {
            bus.publish(event);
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

    /// The session-build seam `start` goes through. In production it is exactly
    /// `build_session`; under test it can be swapped for a hook that sleeps and
    /// returns a fake session, to exercise the lifecycle race deterministically.
    fn make_session(&self, params: &StartParams) -> Result<Session, EngineError> {
        #[cfg(test)]
        {
            let factory = self.test_session_factory.lock().clone();
            if let Some(factory) = factory {
                return factory();
            }
        }
        self.build_session(params)
    }

    #[cfg(test)]
    fn set_test_session_factory(&self, factory: Arc<SessionFactory>) {
        *self.test_session_factory.lock() = Some(factory);
    }

    /// Build the live session, choosing a same-codec PASSTHROUGH graph or today's
    /// transcode graph per the layer-C decision (mode × adaptive × static gates ×
    /// GOP preflight). A `force`-ineligible request is a typed start failure.
    fn build_session(&self, params: &StartParams) -> Result<Session, EngineError> {
        let resolved = resolve_session_encode(self.platform, params)?;
        match self.resolve_passthrough_decision(params, &resolved)? {
            PassthroughDecision::Passthrough { kind, gop_probe_ms } => {
                self.build_passthrough_session(params, &resolved, kind, gop_probe_ms)
            }
            PassthroughDecision::Transcode {
                gop_probe_outcome,
                gop_probe_ms,
                log_reason,
            } => {
                if log_reason != "passthrough-off" {
                    eprintln!("video passthrough resolved to transcode: {log_reason}");
                }
                self.build_transcode_session(params, resolved, gop_probe_outcome, gop_probe_ms)
            }
        }
    }

    /// Resolve whether this `start` builds a passthrough or transcode session (layer
    /// C). Resolves the active capture device + codec-matched kind, applies the
    /// static gates, then the mode × adaptive × GOP-probe matrix. A `force`
    /// ineligibility is surfaced as a typed `params.invalid` naming the reason.
    fn resolve_passthrough_decision(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
    ) -> Result<PassthroughDecision, EngineError> {
        let mode = params.video_passthrough.unwrap_or_default();
        if mode == VideoPassthrough::Off {
            return Ok(PassthroughDecision::Transcode {
                gop_probe_outcome: "skipped",
                gop_probe_ms: None,
                log_reason: "passthrough-off",
            });
        }
        let overlay = resolved.overrides.bitrate_overlay.unwrap_or(true);
        let active = self.resolve_active_capture(params, resolved);
        let static_result = static_passthrough_eligibility(
            active.as_ref().map(|(_, k)| k),
            active.as_ref().map(|(d, _)| d),
            resolved.video,
            overlay,
            &resolved.overrides,
        );
        let adaptive_active = params.bitrate.balancer != BalancerAlgorithm::Fixed;
        let probe_kind = static_result.as_ref().ok().cloned();
        decide_passthrough(mode, adaptive_active, static_result, || match &probe_kind {
            Some(kind) => probe_gop(kind),
            None => GopProbe::Unknown { duration_ms: 0 },
        })
        .map_err(|reason| {
            EngineError::ParamsInvalid(format!(
                "video_passthrough=force is not eligible: {}",
                reason.reason()
            ))
        })
    }

    /// Resolve the active capture device and its codec-matched [`InputKind`] (layer
    /// A) for a capture `start`: the caller's `input_id`, else the first discovered
    /// device. `None` for a test-pattern / network intent, an empty registry, or a
    /// device whose kind cannot be resolved (never a passthrough candidate).
    fn resolve_active_capture(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
    ) -> Option<(DiscoveredDevice, InputKind)> {
        if matches!(resolved.intent, CaptureIntent::TestPattern)
            || network_leg(resolved.intent).is_some()
        {
            return None;
        }
        let devices = capture_video_devices(&self.device_registry_guard());
        let selected = params.input_id.as_deref();
        let device = selected
            .and_then(|id| devices.iter().find(|d| d.id == id))
            .or_else(|| devices.first())?
            .clone();
        let kind = resolve_input_kind(
            resolved.intent,
            &device,
            &resolved.overrides,
            resolved.video,
        )
        .ok()?;
        Some((device, kind))
    }

    fn build_transcode_session(
        &self,
        params: &StartParams,
        resolved: ResolvedEncode,
        gop_probe_outcome: &'static str,
        gop_probe_ms: Option<u64>,
    ) -> Result<Session, EngineError> {
        let ResolvedEncode {
            profile,
            video,
            overrides,
            base,
            intent,
        } = resolved;

        // Resolved encode group (reporter-of-record, Todo 10) computed up front so
        // a network leg's codec resolver can snapshot it; reused verbatim below.
        let encode_codec = video_codec_label(video).to_string();
        let (encode_resolution, encode_framerate) = resolved_encode_wire(&overrides);
        // Session-level incoming-codec slot (active_encode.input_codec): seeded
        // statically for a compressed capture, resolved asynchronously for a
        // network leg, absent for a raw capture.
        let input_codec: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // The graph builder produces no multi-leg fallbackswitch, so the engine
        // realizes the field-driven encode tail and splices the switch legs on.
        let mut tail = build_encode_tail_spec(&base, video)?;
        // Splice the on-demand preview tap ONLY when a preview server is bound
        // (`run.rs` set the publisher). The tap is a fixed-H.264 640x360 downscale
        // off the raw video feeding the program encoder — independent of the egress
        // `video` codec (Gap 12). Splice can only fail without a program encoder,
        // which the tail always has, so a failure is a real internal error.
        let preview_publisher = self.preview_publisher.get().cloned();
        if preview_publisher.is_some() {
            splice_preview(&mut tail, &PreviewLegSpec::default())
                .map_err(|e| EngineError::Internal(format!("preview leg splice: {e}")))?;
        }
        let bitrate_unit = encoder_bitrate_unit(&base);
        let bitrate_property = encoder_bitrate_property(self.platform, video);
        let realized =
            RealizedGraph::realize(&tail).map_err(|e| map_graph_error(e, profile, video))?;
        let pipeline = realized.pipeline().clone();
        let encoder = realized
            .encoder()
            .ok_or_else(|| EngineError::Internal("realized graph has no encoder".to_string()))?
            .element()
            .clone();
        let appsink = realized
            .program_sink()
            .ok_or_else(|| EngineError::Internal("realized graph has no program sink".to_string()))?
            .element()
            .clone();
        drop(realized);
        let switch = pipeline.by_name(VIDEO_SWITCH_NAME).ok_or_else(|| {
            EngineError::Internal("realized graph has no video switch".to_string())
        })?;
        let mux = pipeline.by_name("mux").ok_or_else(|| {
            EngineError::Internal("realized graph has no program mux".to_string())
        })?;

        let out_caps = leg_output_caps(&overrides);
        let caps = gst::Caps::from_str(&out_caps)
            .map_err(|e| EngineError::Internal(format!("output caps: {e}")))?;

        let mut legs = Vec::new();
        // A network ingest source (rtmp/srt) is one dynamic-pad leg spliced onto the
        // same fallbackswitch; in embedded-audio mode its demuxed audio also feeds
        // the program mux (Todo 21). A splice failure (missing plugin) degrades to
        // the test-pattern fallback — start never fails on a best-effort leg.
        if let Some((source_kind, net_kind)) = network_leg(intent) {
            let audio_branch = network_embedded_audio_enabled(&net_kind, params.audio.as_ref())
                .then(|| resolve_network_audio_branch(params.audio.as_ref()));
            // The network leg's incoming codec is unknown until the demux exposes
            // its first pad (after the publisher connects); the cell records it and
            // self-repairs the initial status with ONE fresh publish.
            let net_active = params
                .input_id
                .clone()
                .unwrap_or_else(|| source_kind.as_str().to_string());
            let codec_cell = Arc::new(NetworkCodecCell::new(
                Arc::clone(&input_codec),
                self.bus.get().cloned(),
                Some(net_active.clone()),
                params.pipeline.clone(),
                ActiveEncode {
                    codec: encode_codec.clone(),
                    resolution: encode_resolution.clone(),
                    framerate: encode_framerate,
                    active_input: Some(net_active),
                    decoder: None,
                    input_codec: None,
                    passthrough: Some(false),
                    gop_probe_outcome: Some(gop_probe_outcome.to_string()),
                    gop_probe_ms,
                    frames_emitted: None,
                    pipeline_playing: None,
                },
            ));
            match splice_network_leg(
                &pipeline,
                &switch,
                &mux,
                &net_kind,
                &caps,
                legs.len(),
                audio_branch,
                Some(codec_cell),
            ) {
                Ok(pad) => legs.push(Leg {
                    id: source_kind.as_str().to_string(),
                    sink_pad: pad,
                }),
                Err(e) => eprintln!(
                    "network ingest '{}' unavailable, skipping: {e}",
                    source_kind.as_str()
                ),
            }
        } else if !matches!(intent, CaptureIntent::TestPattern) {
            // Real capture legs — one per discovered video device — spliced onto the
            // same fallbackswitch, so every `list-devices` id is a valid switch-input
            // target (single id namespace). A test-pattern intent (or a device-less
            // host) builds none, so the CI path stays exactly the two test legs.
            let devices = capture_video_devices(&self.device_registry_guard());
            let selected = params.input_id.as_deref();
            let build = CaptureLegBuild {
                out_caps: &out_caps,
                intent,
                overrides: &overrides,
                platform: self.platform,
                video,
            };
            for device in &devices {
                match splice_capture_leg(&pipeline, &switch, &build, device, legs.len()) {
                    Ok(pad) => legs.push(Leg {
                        id: device.id.clone(),
                        sink_pad: pad,
                    }),
                    Err(e) if selected == Some(device.id.as_str()) => return Err(e),
                    Err(e) => {
                        eprintln!("capture device '{}' unavailable, skipping: {e}", device.id)
                    }
                }
            }
            // Seed the incoming codec for a compressed capture (static mapping); a
            // raw capture leaves it absent. The active device is the caller's
            // selection, else the first discovered device (the default active leg).
            let active_device = selected
                .and_then(|id| devices.iter().find(|d| d.id == id))
                .or_else(|| devices.first());
            if let Some(device) = active_device {
                if let Ok(kind) = resolve_input_kind(intent, device, &overrides, video) {
                    *input_codec.lock() = capture_input_codec_token(&kind);
                }
            }
        }
        // Test-pattern fallback legs (always present behind the same switch).
        for (id, pattern) in [LEG_A, LEG_B] {
            let pad = build_leg(&pipeline, &switch, &caps, legs.len(), pattern)?;
            legs.push(Leg {
                id: id.to_string(),
                sink_pad: pad,
            });
        }

        let metrics = Arc::new(Mutex::new(SwitchMetrics::default()));
        attach_switch_metrics(&switch, &metrics)?;

        let initial = params.input_id.clone().unwrap_or_else(|| {
            legs.first()
                .map(|l| l.id.clone())
                .unwrap_or_else(|| LEG_A.0.to_string())
        });
        let initial_pad = legs
            .iter()
            .find(|l| l.id == initial)
            .map(|l| &l.sink_pad)
            .ok_or_else(|| EngineError::DeviceNotFound(initial.clone()))?;
        switch.set_property("active-pad", initial_pad);

        let mut switch_engine = SwitchEngine::new(SwitchPolicy::default());
        for leg in &legs {
            switch_engine
                .add_source(&leg.id)
                .and_then(|_| switch_engine.pre_rolled(&leg.id))
                .map_err(|e| EngineError::Internal(format!("switch engine setup: {e}")))?;
        }
        switch_engine
            .switch_to(&initial)
            .map_err(|e| EngineError::Internal(format!("initial switch: {e}")))?;

        let transport = self.make_transport_unconnected()?;
        let transport_cfg = self.transport_config(params);
        set_encoder_bitrate(
            &encoder,
            bitrate_property,
            bitrate_unit,
            params.bitrate.max_bitrate,
        );
        let liveness = Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, self.now_ms()));
        let reconnect_request = Arc::new(AtomicBool::new(false));
        let spool = self.build_spool()?;
        attach_appsink(
            &appsink,
            &transport,
            Arc::clone(&liveness),
            Arc::clone(&reconnect_request),
            self.origin,
            spool.clone(),
        )?;

        // Recover the spliced preview leg (if the tee splice ran), pump its appsink
        // onto the preview bus, and install it into the shared activation handle.
        // It stays idle (encoder below PLAYING, zero cost) until a WS consumer
        // connects — the server flips `LegControl` then.
        if let Some(publisher) = preview_publisher {
            if let Some(leg) = PreviewLeg::from_pipeline(&pipeline) {
                attach_preview_publisher(leg.sink(), publisher, None);
                self.preview_leg.install(leg);
            }
        }

        let is_network = network_leg(intent).is_some();
        let (audio, active_audio) =
            self.build_program_audio(&pipeline, &mux, params.audio.as_ref(), is_network)?;

        Ok(Session {
            pipeline,
            mode: SessionMode::Transcode,
            switch: Some(switch),
            encoder: Some(encoder),
            bitrate_unit,
            bitrate_property,
            legs,
            transport,
            transport_cfg,
            reconnect: ReconnectController::with_defaults(),
            reconnect_request,
            switch_engine,
            metrics,
            liveness,
            audio,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            active_audio,
            input_codec,
            min_kbps: params.bitrate.min_bitrate,
            max_bps: Arc::new(AtomicI32::new(kbps_to_bps_i32(params.bitrate.max_bitrate))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active: initial,
            active_profile: params.pipeline.clone(),
            encode_codec,
            encode_resolution,
            encode_framerate,
            encode_decoder: None,
            spool,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome,
            gop_probe_ms,
        })
    }

    /// Build a same-codec PASSTHROUGH session: the compressed capture muxed straight
    /// into the program with NO decoder, NO encoder, NO fallbackswitch, and NO
    /// test-pattern fallback leg. The adaptive-bitrate thread is never started (the
    /// bus watch still is — see [`Self::spawn_threads`]); a source failure surfaces
    /// as a typed session error, never a silent pattern switch. Streaming preview is
    /// unavailable here (no encoder to tap) — the preview server reports
    /// `passthrough-active`.
    fn build_passthrough_session(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
        kind: InputKind,
        gop_probe_ms: u64,
    ) -> Result<Session, EngineError> {
        let video = resolved.video;
        let (encode_resolution, encode_framerate) = resolved_encode_wire(&resolved.overrides);
        let encode_codec = video_codec_label(video).to_string();
        let input_token = capture_input_codec_token(&kind);

        let source = SourceSpec::build(kind.clone());
        let spec = graph::build_passthrough(&source).ok_or_else(|| {
            EngineError::Internal(format!(
                "passthrough graph builder rejected {} (not a compressed capture)",
                kind.tag()
            ))
        })?;
        let realized = RealizedGraph::realize(&spec)
            .map_err(|e| map_graph_error(e, resolved.profile, video))?;
        let pipeline = realized.pipeline().clone();
        let appsink = realized
            .program_sink()
            .ok_or_else(|| {
                EngineError::Internal("passthrough graph has no program sink".to_string())
            })?
            .element()
            .clone();
        drop(realized);

        // The single passthrough source IS the (only) leg; its id is the applied
        // device id, so `active_encode.active_input` and `list-devices` agree.
        let active = params
            .input_id
            .clone()
            .unwrap_or_else(|| SourceKind::LibuvcH264.as_str().to_string());

        let transport = self.make_transport_unconnected()?;
        let transport_cfg = self.transport_config(params);
        let liveness = Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, self.now_ms()));
        let reconnect_request = Arc::new(AtomicBool::new(false));
        let spool = self.build_spool()?;
        attach_appsink(
            &appsink,
            &transport,
            Arc::clone(&liveness),
            Arc::clone(&reconnect_request),
            self.origin,
            spool.clone(),
        )?;

        // No preview leg is spliced (there is no encoder to tap): mark the shared
        // preview director so the WS server reports `passthrough-active`.
        self.preview_leg.enter_passthrough();

        // The passthrough graph muxes parse-only video + encoded audio together;
        // the selected ALSA/silence branch feeds the same program `mpegtsmux`, so
        // audio survives a same-codec passthrough exactly as it does a transcode.
        let mux = pipeline.by_name("mux").ok_or_else(|| {
            EngineError::Internal("passthrough graph has no program mux".to_string())
        })?;
        let (audio, active_audio) =
            self.build_program_audio(&pipeline, &mux, params.audio.as_ref(), false)?;

        Ok(Session {
            pipeline,
            mode: SessionMode::Passthrough,
            switch: None,
            encoder: None,
            bitrate_unit: BitrateUnit::BitsPerSecond,
            bitrate_property: "bitrate",
            legs: Vec::new(),
            transport,
            transport_cfg,
            reconnect: ReconnectController::with_defaults(),
            reconnect_request,
            switch_engine: SwitchEngine::new(SwitchPolicy::default()),
            metrics: Arc::new(Mutex::new(SwitchMetrics::default())),
            liveness,
            audio,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            active_audio,
            input_codec: Arc::new(Mutex::new(input_token.clone())),
            min_kbps: params.bitrate.min_bitrate,
            max_bps: Arc::new(AtomicI32::new(kbps_to_bps_i32(params.bitrate.max_bitrate))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active,
            active_profile: params.pipeline.clone(),
            encode_codec,
            encode_resolution,
            encode_framerate,
            encode_decoder: None,
            spool,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome: "eligible",
            gop_probe_ms: Some(gop_probe_ms),
        })
    }

    /// Resolve and attach the program audio branch into `mux` per the wire
    /// [`AudioPlan`]: `device` pre-flights the ALSA open (a busy device is the
    /// typed `audio-device-unavailable` start failure) then attaches a device⇄
    /// silence switch; `default`/silence attaches a silent track; `none` and
    /// network-embedded attach nothing here. Returns the switched-branch handle
    /// (driven by the actuator thread) and the initial active-leg id.
    #[allow(clippy::type_complexity)]
    fn build_program_audio(
        &self,
        pipeline: &gst::Pipeline,
        mux: &gst::Element,
        audio: Option<&AudioConfig>,
        is_network: bool,
    ) -> Result<(Option<Arc<Mutex<ProgramAudioBranch>>>, Option<String>), EngineError> {
        let plan = resolve_audio_plan(
            audio.and_then(|a| a.mode),
            audio.and_then(|a| a.device.as_deref()),
            is_network,
        )
        .map_err(|DeviceModeNeedsDevice| {
            EngineError::ParamsInvalid(
                "audio-device-unavailable: audio.mode=device requires an audio.device".to_string(),
            )
        })?;
        let delay_ms = clamp_audio_delay_ms_signed(audio.and_then(|a| a.delay_ms).unwrap_or(0));
        let enc = resolve_network_audio_branch(audio);
        match plan {
            AudioPlan::Disabled | AudioPlan::NetworkEmbedded => Ok((None, None)),
            AudioPlan::Silence => match attach_silence_audio(pipeline, mux, &enc, delay_ms) {
                Ok(()) => Ok((None, Some(AUDIO_SILENCE_LEG_ID.to_string()))),
                Err(e) => {
                    eprintln!("silence audio branch unavailable, streaming video-only: {e}");
                    Ok((None, None))
                }
            },
            AudioPlan::Device { device } => {
                probe_alsa_open(&device, Duration::from_secs(2))?;
                let device_id = audio
                    .and_then(|a| a.device.as_deref())
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or(device.as_str())
                    .to_string();
                let branch =
                    attach_device_audio(pipeline, mux, &device_id, &device, &enc, delay_ms)?;
                let active = branch.active_id();
                Ok((Some(Arc::new(Mutex::new(branch))), Some(active)))
            }
        }
    }

    fn transport_config(&self, params: &StartParams) -> TransportConfig {
        let mut cfg = TransportConfig::new(params.srt.host.clone(), params.srt.port)
            .with_latency_ms(params.srt.latency_ms as i32);
        if let Some(max) = params.srt.latency_max_ms {
            cfg = cfg.with_latency_max_ms(max);
        }
        if let Some(id) = &params.srt.streamid {
            cfg = cfg.with_stream_id(id.clone());
        }
        if params.srt.reduced_packet_size == Some(true) {
            cfg = cfg.reduced_packet_size();
        }
        if let Some(filter) = &params.srt.fec {
            cfg = cfg
                .with_fec(filter.clone())
                .with_receiver_supports_fec(params.srt.receiver_supports_fec);
        }
        cfg
    }

    /// Resolve and instantiate the transport for the configured relay protocol,
    /// WITHOUT connecting: the blocking `start`/connect is offloaded to a
    /// `spawn_blocking` thread by [`EngineControl::start`] (C4), since on a flaky
    /// link the SRT/SRTLA handshake can stall the async worker for seconds.
    fn make_transport_unconnected(&self) -> Result<Arc<dyn Transport>, EngineError> {
        // The relay protocol is a device config setting (CeraUI's relay.schema.ts),
        // so the engine resolves the transport through the one make_transport seam
        // rather than naming a concrete one. `rist` resolves only when built
        // --features rist; otherwise it surfaces a typed NotImplemented here.
        let protocol = self.cfg.lock().srt.relay_protocol;
        let proto = map_protocol(protocol);
        let transport = make_transport(proto)
            .map_err(|e| EngineError::Internal(format!("{proto} transport unavailable: {e}")))?;
        Ok(Arc::from(transport))
    }

    /// Build the egress spool ring when `[spool] enabled`; otherwise `None` so the
    /// live path is byte-identical to a build without the spool (Task 29). Opening
    /// it creates the segment dir on `/data` and clears any crashed-session
    /// leftovers — a flag-OFF engine never touches the disk.
    fn build_spool(&self) -> Result<Option<Arc<DiskSpool>>, EngineError> {
        let (enabled, max_bytes, data_reserve_bytes, dir) = {
            let cfg = self.cfg.lock();
            (
                cfg.spool.enabled,
                cfg.spool.max_bytes,
                cfg.spool.data_reserve_bytes,
                cfg.spool.dir.clone(),
            )
        };
        if !enabled {
            return Ok(None);
        }
        let budget = SpoolBudget {
            max_bytes,
            data_reserve_bytes,
        };
        let spool = DiskSpool::open(PathBuf::from(dir), budget)
            .map_err(|e| EngineError::Internal(format!("spool open: {e}")))?;
        Ok(Some(Arc::new(spool)))
    }

    /// Start the per-session control threads. The BUS watch (error propagation +
    /// EOS handling) always starts; the adaptive-bitrate thread starts ONLY for a
    /// transcode session — a passthrough graph has no encoder to drive, so the loop
    /// would have nothing to adapt and the plan splits the two startups apart.
    fn spawn_threads(&self, session: &mut Session, algo: BalancerAlgorithm) {
        if let Some(encoder) = session.encoder.clone() {
            let cfg = self.cfg.lock().clone();
            let bitrate_cfg = bitrate_config(&cfg, session.min_kbps, session.max_bps_kbps(), algo);
            let runner = BalancerRunner::new(
                &bitrate_cfg,
                None,
                cfg.srt.latency as i32,
                PAYLOAD_FULL as i32,
            )
            .expect("balancer algorithm is a known kind");

            let transport = Arc::clone(&session.transport);
            let unit = session.bitrate_unit;
            let property = session.bitrate_property;
            let max_bps = Arc::clone(&session.max_bps);
            let min_bps = kbps_to_bps_i32(session.min_kbps);
            let bus = self.bus.get().cloned();
            let origin = self.origin;
            let stop = Arc::clone(&session.bitrate_stop);
            session.bitrate_thread = Some(thread::spawn(move || {
                bitrate_loop(
                    transport,
                    move |kbps| set_encoder_bitrate(&encoder, property, unit, kbps),
                    runner,
                    max_bps,
                    min_bps,
                    bus,
                    origin,
                    stop,
                );
            }));
        }

        if let Some(gst_bus) = session.pipeline.bus() {
            let bus = self.bus.get().cloned();
            let stop = Arc::clone(&session.bus_stop);
            session.bus_thread = Some(thread::spawn(move || {
                bus_loop(gst_bus, bus, stop);
            }));
        }

        if let Some(branch) = session.audio.clone() {
            let stop = Arc::clone(&session.audio_stop);
            session.audio_thread = Some(thread::spawn(move || {
                audio_actuator_loop(branch, stop);
            }));
        }
    }

    fn preview_start(&self, tier: PreviewTier) -> Result<PreviewSessionResult, EngineError> {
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

    fn preview_signal(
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

    fn preview_stop(&self, session_id: String) -> Result<PreviewSessionResult, EngineError> {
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

    /// Drain the appsink's send-failure trigger and, when raised, drive ONE
    /// in-process transport reconnect episode (`stop`→backoff→`start`) so a
    /// transient drop recovers without waiting for the watchdog→systemd restart.
    /// A spent bounded window (or a permanent reject) surfaces a terminal error
    /// and defers to the watchdog/systemd backstop. Driven from the `run`
    /// supervision loop (no extra thread); the backoff sleeps run WITHOUT holding
    /// `inner` so the watchdog ping and other IPC calls keep progressing.
    pub fn reconnect_tick(&self) {
        let (transport, cfg, mut controller, liveness, spool, active_profile, active_encode) = {
            let inner = self.inner.lock();
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            if !session.reconnect_request.swap(false, Ordering::AcqRel) {
                return;
            }
            // A prior episode already exhausted the window: the backstop owns
            // recovery from here, and re-driving would reset it (begin()).
            if session.reconnect.state() == ReconnectState::Failed {
                return;
            }
            (
                Arc::clone(&session.transport),
                session.transport_cfg.clone(),
                session.reconnect,
                Arc::clone(&session.liveness),
                session.spool.clone(),
                session.active_profile.clone(),
                session.active_encode(),
            )
        };

        let outcome = ReconnectArm {
            transport: &transport,
            cfg: &cfg,
            controller: &mut controller,
            liveness: &liveness,
        }
        .drive(&RealClock, self.now_ms());

        // A successful reconnect with a ring that buffered while every link was
        // down opens a drain session: the bounded `drain_tick` replays it (so the
        // run loop and the watchdog ping stay live during a big flush) and
        // disengages once it catches up. Keep the ring engaged for now so the
        // appsink keeps buffering new chunks at the tail, preserving FIFO order.
        let start_drain = matches!(outcome, ReconnectOutcome::Reconnected { .. })
            && spool.as_ref().is_some_and(|s| s.is_engaged());
        {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                session.reconnect = controller;
                if start_drain {
                    session.draining = true;
                    session.drain_first_packet = true;
                }
            }
        }

        match outcome {
            ReconnectOutcome::Reconnected { .. } => {
                self.publish(streaming_status(None, active_profile, active_encode));
            }
            ReconnectOutcome::Exhausted { .. } | ReconnectOutcome::Permanent { .. } => {
                self.publish(Event::Error {
                    seq: 0,
                    code: ProcessErrorCode::SrtConnectionLost,
                    source: ProcessErrorSource::Engine,
                    reason: Some(
                        "transport reconnect exhausted; deferring to watchdog restart".to_string(),
                    ),
                });
            }
        }
    }

    /// Replay the engaged spool back to the transport in ONE bounded batch — one
    /// per run-loop iteration ([`DRAIN_BATCH_CHUNKS`]) — so a large backlog drains
    /// over several ticks while the loop keeps petting the watchdog and answering
    /// SIGTERM. The first replayed TS packet of the session is marked discontinuous
    /// (Task 30); the spool stays engaged (appsink still buffers to the tail,
    /// preserving FIFO order) until the ring catches up, at which point
    /// [`DiskSpool::drain_next`] disengages it under the ring lock and the engine
    /// publishes a resumed-streaming status. A no-op unless a drain session is open
    /// (set by `reconnect_tick` on recovery). The blocking `transport.send`s run
    /// WITHOUT holding `inner`, mirroring `reconnect_tick`.
    pub fn drain_tick(&self) {
        let (transport, spool, mut first_packet, active_profile, active_encode) = {
            let inner = self.inner.lock();
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            if !session.draining {
                return;
            }
            let Some(spool) = session.spool.clone() else {
                return;
            };
            (
                Arc::clone(&session.transport),
                spool,
                session.drain_first_packet,
                session.active_profile.clone(),
                session.active_encode(),
            )
        };

        let mut result = DrainBatch::More;
        for _ in 0..DRAIN_BATCH_CHUNKS {
            match spool.drain_next() {
                Ok(DrainStep::Chunk(mut chunk)) => {
                    if first_packet {
                        mark_chunk_discontinuous(&mut chunk);
                        first_packet = false;
                    }
                    if transport.send(&chunk).is_err() {
                        result = DrainBatch::SendFailed;
                        break;
                    }
                }
                Ok(DrainStep::Done) => {
                    result = DrainBatch::Done;
                    break;
                }
                Err(e) => {
                    eprintln!("spool drain read failed: {e}");
                    result = DrainBatch::ReadFailed;
                    break;
                }
            }
        }

        if matches!(result, DrainBatch::ReadFailed) {
            spool.set_engaged(false);
        }
        {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                session.drain_first_packet = first_packet;
                if !matches!(result, DrainBatch::More) {
                    session.draining = false;
                }
                if matches!(result, DrainBatch::SendFailed) {
                    session.reconnect_request.store(true, Ordering::Release);
                }
            }
        }

        if matches!(result, DrainBatch::Done | DrainBatch::ReadFailed) {
            self.publish(streaming_status(None, active_profile, active_encode));
        }
    }

    /// Publish rate-limited egress-spool buffering telemetry (Task 32). Driven
    /// each supervision-loop iteration; emits a `Status` only on a state edge —
    /// the ring engaging (buffering starts) or draining (recovered), or a newly
    /// crossed disk-usage warning — or on the 1 s heartbeat while buffering, so
    /// the bus is never spammed (the SRT-stats cadence). A no-op with no session
    /// or no spool configured. Reads the ring snapshot WITHOUT holding `inner`
    /// across the spool locks, mirroring `drain_tick`.
    pub fn buffering_tick(&self) {
        let spool = {
            let inner = self.inner.lock();
            inner.session.as_ref().and_then(|s| s.spool.clone())
        };
        let Some(spool) = spool else {
            let mut st = self.buffering.lock();
            st.engaged = false;
            st.warning = false;
            return;
        };

        let engaged = spool.is_engaged();
        let spooled = spool.spooled_bytes();
        let budget = spool.effective_budget();
        let headroom = budget.saturating_sub(spooled);
        let warning = spool_disk_warning(spooled, budget);
        let now = self.now_ms();

        let publish = {
            let mut st = self.buffering.lock();
            let engage_edge = engaged && !st.engaged;
            let disengage_edge = !engaged && st.engaged;
            let warning_edge = engaged && warning && !st.warning;
            let heartbeat =
                engaged && now.saturating_sub(st.last_publish_ms) >= BUFFERING_HEARTBEAT_MS;
            let should = engage_edge || disengage_edge || warning_edge || heartbeat;
            if should {
                st.engaged = engaged;
                st.warning = engaged && warning;
                st.last_publish_ms = now;
            }
            should
        };

        if publish {
            self.publish(Event::buffering_status(engaged, spooled, headroom, warning));
        }
    }

    /// Publish a periodic streaming `Status` liveness heartbeat carrying the
    /// resolved `active_encode` (with the monotonic `frames_emitted` counter and
    /// `pipeline_playing`), so a consumer can detect frame advancement across two
    /// consecutive reads without waiting for a reconnect/start edge. A no-op with
    /// no active session; rate-limited to [`LIVENESS_HEARTBEAT_MS`]. Reads the
    /// session under `inner` and publishes outside the lock — `active_encode()`'s
    /// reads (the cached pipeline state and the relaxed liveness counter) are
    /// non-blocking.
    pub fn liveness_status_tick(&self) {
        let now = self.now_ms();
        if now.saturating_sub(self.liveness_heartbeat_ms.load(Ordering::Relaxed))
            < LIVENESS_HEARTBEAT_MS
        {
            return;
        }
        let status = {
            let inner = self.inner.lock();
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            streaming_status(
                Some(session.active.clone()),
                session.active_profile.clone(),
                session.active_encode(),
            )
        };
        self.liveness_heartbeat_ms.store(now, Ordering::Relaxed);
        self.publish(status);
    }
}

/// Cadence for the periodic liveness `Status` heartbeat
/// ([`Engine::liveness_status_tick`]): 2 s, so a consumer observes the
/// `active_encode.frames_emitted` counter advance across two consecutive reads
/// within its freshness window. Matches CeraUI's health derivation contract (a
/// 5 s freshness threshold ⇒ stale = degraded).
const LIVENESS_HEARTBEAT_MS: u64 = 2000;

/// Heartbeat cadence for the buffering `Status` stream while the ring is engaged
/// — the 1 s SRT-stats cadence, so a long outage refreshes spooled/headroom
/// without spamming the bus.
const BUFFERING_HEARTBEAT_MS: u64 = 1000;

/// Spool usage (as a percent of the effective budget) at which the disk-usage
/// warning is raised.
const SPOOL_WARN_PERCENT: u64 = 80;

/// Whether spooled bytes have crossed the disk-usage warning threshold
/// ([`SPOOL_WARN_PERCENT`] of the effective budget). Always false at a 0 budget
/// (low-space: the ring is not accepting writes anyway).
fn spool_disk_warning(spooled: u64, budget: u64) -> bool {
    budget > 0 && spooled.saturating_mul(100) >= budget.saturating_mul(SPOOL_WARN_PERCENT)
}

impl Session {
    fn max_bps_kbps(&self) -> u32 {
        (self.max_bps.load(Ordering::Relaxed) / 1000).max(0) as u32
    }
}

#[async_trait]
impl EngineControl for Engine {
    async fn start(&self, params: StartParams) -> Result<StartResult, EngineError> {
        // Serialize against stop()/shutdown() for this whole call so neither the
        // build nor the offloaded connect/play can interleave with a teardown
        // (C2/C4). Held until start returns; legal across the spawn_blocking awaits
        // below because it is a tokio (not std) guard.
        let _lifecycle = self.lifecycle.lock().await;
        {
            // Session presence AND state are claimed under ONE lock: a concurrent
            // start that already moved to Starting (but has not committed its
            // session yet) must be rejected here, or both calls build a pipeline
            // and the loser's runs forever with no owner (TOCTOU).
            let mut inner = self.inner.lock();
            if inner.session.is_some() || inner.state != StreamState::Idle {
                return Err(EngineError::AlreadyStreaming);
            }
            inner.state = StreamState::Starting;
        }
        self.publish(Event::status(StreamState::Starting, false, None));

        let algo = params.bitrate.balancer;
        let fail_idle = |engine: &Self, err: EngineError| {
            // Re-arm the idle preview off the now-released device (leave_session
            // rebuilds it if a consumer is still connected) on every start-failure
            // path, mirroring the clean-stop teardown.
            engine.preview_leg.leave_session();
            engine.inner.lock().state = StreamState::Idle;
            engine.publish(Event::status(StreamState::Idle, false, None));
            err
        };
        // Release the capture device from any idle-preview pipeline BEFORE the
        // program graph opens it (Todo 58 device handoff). A bounded NULL join: if
        // the idle pipeline does not release the device in time we fail the start
        // closed rather than racing into a probable V4L2 EBUSY (Todo 10 items 2+6).
        // Symmetric with the leave_session on stop/shutdown/failure.
        if let Err(CaptureLeaseError::SuspendTimeout) = self.preview_leg.enter_session() {
            return Err(fail_idle(
                self,
                EngineError::Internal(
                    "idle preview did not release the capture device within the bound".to_string(),
                ),
            ));
        }
        let mut session = match self.make_session(&params) {
            Ok(s) => s,
            Err(e) => return Err(fail_idle(self, e)),
        };

        // Offload the transport connect off the async worker: the SRT/SRTLA
        // handshake can block for seconds on a flaky link, and every other IPC
        // call (and the watchdog ping) must stay answerable meanwhile. The
        // unconnected transport was made in build_session; we connect it here.
        let tcfg = self.transport_config(&params);
        let connect_transport = Arc::clone(&session.transport);
        let connected = match tokio::task::spawn_blocking(move || connect_transport.start(&tcfg))
            .await
        {
            Ok(res) => res.map_err(|e| EngineError::Internal(format!("transport connect: {e}"))),
            Err(join) => Err(EngineError::Internal(format!(
                "connect task failed: {join}"
            ))),
        };
        if let Err(e) = connected {
            return Err(fail_idle(self, e));
        }

        // Offload the PLAYING transition + its up-to-5 s state wait the same way.
        let play_pipeline = session.pipeline.clone();
        let played = match tokio::task::spawn_blocking(move || {
            play_pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| EngineError::Internal(format!("set PLAYING: {e}")))?;
            let (res, _, _) = play_pipeline.state(gst::ClockTime::from_seconds(5));
            res.map_err(|e| EngineError::Internal(format!("pipeline did not reach PLAYING: {e}")))
        })
        .await
        {
            Ok(res) => res,
            Err(join) => Err(EngineError::Internal(format!("play task failed: {join}"))),
        };
        if let Err(e) = played {
            // ADR-0005 teardown order (pipeline NULL → transport close) stays in
            // ONE closure so the half-started session is unwound off the worker.
            let null_pipeline = session.pipeline.clone();
            let null_transport = Arc::clone(&session.transport);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = null_pipeline.set_state(gst::State::Null);
                null_transport.stop();
            })
            .await;
            return Err(fail_idle(self, e));
        }

        self.spawn_threads(&mut session, algo);

        let active = session.active.clone();
        let active_profile = session.active_profile.clone();
        let active_encode = session.active_encode();
        let session_id;
        {
            let mut inner = self.inner.lock();
            inner.counter += 1;
            session_id = format!("cs-{}", inner.counter);
            session.session_id = session_id.clone();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        self.publish(streaming_status(
            Some(active),
            active_profile,
            active_encode,
        ));

        Ok(StartResult {
            session_id,
            state: StreamState::Streaming,
        })
    }

    async fn stop(&self, _params: Option<StopParams>) -> Result<StopResult, EngineError> {
        // Serialize against an in-flight start() for this whole call so we never
        // no-op on the transient Starting/session:None state and orphan the late
        // start's session (C2). Held until stop returns.
        let _lifecycle = self.lifecycle.lock().await;
        let was_streaming = {
            let mut inner = self.inner.lock();
            if inner.session.is_none() {
                return Ok(StopResult {
                    state: StreamState::Idle,
                });
            }
            inner.state = StreamState::Stopping;
            true
        };
        if was_streaming {
            self.publish(Event::status(StreamState::Stopping, false, None));
        }
        // Take the session OUT from under the lock before tearing it down:
        // teardown blocks on thread joins and a GStreamer NULL transition
        // (hundreds of ms on an SBC, unbounded if an element hangs), so it runs on
        // a spawn_blocking thread (C4) — the async worker stays free to answer
        // other RPCs and the watchdog ping keeps acquiring `inner` meanwhile.
        let session = {
            let mut inner = self.inner.lock();
            inner.session.take()
        };
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        // Drop the now-dead program preview leg and leave session mode: the device
        // is released, so re-arm the idle preview pipeline if a consumer is still
        // connected (Todo 58). The desired-active flag survives the transition.
        self.preview_leg.leave_session();
        {
            let mut inner = self.inner.lock();
            inner.state = StreamState::Idle;
        }
        self.publish(Event::status(StreamState::Idle, false, None));
        Ok(StopResult {
            state: StreamState::Idle,
        })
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
        let devices = registry.list().into_iter().map(map_device).collect();
        Ok(ListDevicesResult { devices })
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
        let profile = cerastream_hal::profile(self.platform);
        let caps = profile.capabilities();
        let source = if self.cfg.lock().platform.hardware.is_some() {
            "override"
        } else {
            "detected"
        };
        Ok(GetCapabilitiesResult {
            platform: PlatformCaps {
                supports_h265: caps.supports_h265,
                hardware_accelerated: caps.hardware_accelerated,
                max_resolution: format!(
                    "{}x{}",
                    caps.max_resolution.width, caps.max_resolution.height
                ),
                hardware_kind: Some(self.platform.as_str().to_owned()),
                source: Some(source.to_owned()),
            },
            encoder: EncoderCaps {
                codecs: vec![
                    codec_str(profile.h265_encoder().codec).to_owned(),
                    codec_str(profile.h264_encoder().codec).to_owned(),
                ],
                bitrate_range: BitrateRangeCaps {
                    min: caps.bitrate_range.min,
                    max: caps.bitrate_range.max,
                    unit: bitrate_unit_str(caps.bitrate_range.unit).to_owned(),
                },
            },
            sources: profile
                .supported_source_kinds()
                .iter()
                .map(|d| VideoSourceCap {
                    id: d.id.to_owned(),
                    supports_audio: d.supports_audio,
                    supports_resolution_override: d.supports_resolution_override,
                    supports_framerate_override: d.supports_framerate_override,
                    default_resolution: d.default_resolution.to_owned(),
                    default_framerate: d.default_framerate,
                })
                .collect(),
            audio_live_switch: Some(true),
            latency_range: Some(LatencyRangeCaps {
                min: cerastream_ipc::constants::LATENCY_MIN_MS,
                default: cerastream_ipc::constants::LATENCY_DEFAULT_MS,
                max: cerastream_ipc::constants::LATENCY_MAX_MS,
            }),
            fec_capable: Some(true),
            supported_profiles: Some(
                cerastream_ipc::constants::SUPPORTED_PROFILES
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
            ),
            profile_catalog_version: Some(
                cerastream_ipc::constants::PROFILE_CATALOG_VERSION.to_owned(),
            ),
            preview: self.preview_availability.get().cloned(),
            network_embedded_audio: Some(true),
            features: Some(
                cerastream_ipc::constants::ENGINE_FEATURES
                    .iter()
                    .map(|f| (*f).to_owned())
                    .collect(),
            ),
        })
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

/// Switch-pad id of the silence companion leg (`switch-audio` targets it, and the
/// actuator names it on failover).
const AUDIO_SILENCE_LEG_ID: &str = "silence";

/// A device⇄silence audio `fallbackswitch` branch owned by the PROGRAM pipeline
/// and feeding an `mpegtsmux` request pad. The health actuator reads the device
/// leg's `is-healthy`, drives `active-pad`, and rebuilds the ALSA source in place
/// on a starve (a USB replug does not self-heal an `alsasrc`).
struct ProgramAudioBranch {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    device_id: String,
    device: String,
    device_pad: gst::Pad,
    silence_pad: gst::Pad,
    device_head: gst::Element,
    alsasrc: gst::Element,
    active: AudioLeg,
}

impl ProgramAudioBranch {
    /// The `fallbackswitch` verdict for the device leg — the actuator's health
    /// input.
    fn device_healthy(&self) -> bool {
        self.device_pad.property::<bool>("is-healthy")
    }

    /// Point `active-pad` at `leg` and record it (so reporting/`switch-audio`
    /// agree with the actuator).
    fn select(&mut self, leg: AudioLeg) {
        let pad = match leg {
            AudioLeg::Device => &self.device_pad,
            AudioLeg::Silence => &self.silence_pad,
        };
        self.switch.set_property("active-pad", pad);
        self.active = leg;
    }

    /// The wire id of the currently active leg (device id or `silence`).
    fn active_id(&self) -> String {
        match self.active {
            AudioLeg::Device => self.device_id.clone(),
            AudioLeg::Silence => AUDIO_SILENCE_LEG_ID.to_string(),
        }
    }

    /// Manually point the switch at a leg named by `id` (the device id or
    /// `silence`) — the `switch-audio` path.
    fn set_active_by_id(&mut self, id: &str) -> Result<String, EngineError> {
        let leg = if id == self.device_id {
            AudioLeg::Device
        } else if id == AUDIO_SILENCE_LEG_ID {
            AudioLeg::Silence
        } else {
            return Err(EngineError::AudioDeviceNotFound(id.to_string()));
        };
        self.select(leg);
        Ok(self.active_id())
    }

    /// Recreate the `alsasrc`, re-link it into the leg head, and sync its state —
    /// the explicit device recovery a starved/errored source cannot do itself.
    fn rebuild(&mut self) -> Result<(), EngineError> {
        let _ = self.alsasrc.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&self.alsasrc);
        let src = make("alsasrc")?;
        src.set_property("device", &self.device);
        self.pipeline
            .add(&src)
            .map_err(|e| EngineError::Internal(format!("re-add alsasrc: {e}")))?;
        link(&src, &self.device_head)?;
        src.sync_state_with_parent()
            .map_err(|e| EngineError::Internal(format!("sync rebuilt alsasrc: {e}")))?;
        self.alsasrc = src;
        Ok(())
    }
}

/// Resolve the wire audio-codec id onto the graph `AudioCodec`. An unknown id
/// falls back to AAC (audio is best-effort — it never fails `start`) with a log,
/// per the same "audio plugin absence must not fail start" rule.
fn resolve_audio_codec(codec: Option<&str>) -> AudioCodec {
    match codec.map(|c| c.trim().to_ascii_lowercase()).as_deref() {
        Some("opus") => AudioCodec::Opus,
        None | Some("aac") => AudioCodec::Aac,
        Some(other) => {
            eprintln!("unknown audio codec {other:?}; falling back to AAC");
            AudioCodec::Aac
        }
    }
}

/// Build a normalized audio leg head (`audioconvert → audioresample →
/// capsfilter(S16LE/48k/stereo) → queue`) into `pipeline`, link its queue src into
/// a fresh `switch` sink pad at `priority`, and return the (head sink element,
/// switch sink pad).
fn build_audio_leg_chain(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    priority: u32,
) -> Result<(gst::Element, gst::Pad), EngineError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter.set_property("caps", &caps);
    let queue = make("queue")?;
    for e in [&convert, &resample, &capsfilter, &queue] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add audio leg element: {err}")))?;
    }
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("fallbackswitch denied an audio sink pad".into()))?;
    sink_pad.set_property("priority", priority);
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio leg queue has no src pad".into()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link audio leg into switch: {e}")))?;
    Ok((convert, sink_pad))
}

/// Build the shared audio tail `queue → a_delay(identity) → encoder → parser →
/// mpegtsmux.sink_%d` from `head` into `mux` using PRE-MADE `encoder`/`parser`
/// (so a missing factory fails before the pipeline is mutated), returning the mux
/// request pad. The `a_delay` identity keeps
/// [`set_audio_delay`]/[`set_audio_delay_signed`] functional on the program
/// pipeline.
fn build_program_audio_tail(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    head: &gst::Element,
    encoder: &gst::Element,
    parser: &gst::Element,
) -> Result<gst::Pad, EngineError> {
    let queue = make("queue")?;
    let a_delay = make("identity")?;
    a_delay.set_property("name", AUDIO_DELAY_ELEMENT);
    for e in [&queue, &a_delay, encoder, parser] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add audio tail element: {err}")))?;
    }
    link(head, &queue)?;
    link(&queue, &a_delay)?;
    link(&a_delay, encoder)?;
    link(encoder, parser)?;

    let mux_sink = mux
        .request_pad_simple("sink_%d")
        .ok_or_else(|| EngineError::Internal("mpegtsmux denied an audio sink pad".into()))?;
    let parser_src = parser
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio parser has no src pad".into()))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| EngineError::Internal(format!("link program audio into mux: {e}")))?;
    Ok(mux_sink)
}

/// Make the encode `(encoder, parser)` pair for a program audio branch up front —
/// a missing factory fails here, before any pipeline mutation, so a best-effort
/// caller can degrade to video-only without leaving orphaned elements.
fn make_audio_encode_pair(
    branch: &NetworkAudioBranch,
) -> Result<(gst::Element, gst::Element), EngineError> {
    Ok((make(branch.encoder)?, make(branch.parser)?))
}

/// Attach a single silent-audio leg (`audiotestsrc wave=silence`) into the program
/// mux. A valid, always-present audio track that is NEVER a test tone — the
/// `default`/no-device capture case and the device-branch's own companion source.
fn make_silence_source() -> Result<gst::Element, EngineError> {
    let src = make("audiotestsrc")?;
    src.set_property("is-live", true);
    src.set_property_from_str("wave", "silence");
    Ok(src)
}

/// Attach the silence-only program audio branch (no switch, no actuator) into
/// `mux` and apply the initial signed A/V delay.
fn attach_silence_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    branch: &NetworkAudioBranch,
    delay_ms: i32,
) -> Result<(), EngineError> {
    let src = make_silence_source()?;
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter.set_property("caps", &caps);
    let (encoder, parser) = make_audio_encode_pair(branch)?;
    for e in [&src, &convert, &resample, &capsfilter] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add silence element: {err}")))?;
    }
    link(&src, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    build_program_audio_tail(pipeline, mux, &capsfilter, &encoder, &parser)?;
    set_audio_delay_signed(pipeline, delay_ms);
    Ok(())
}

/// Attach the device⇄silence program audio branch into `mux`: an `alsasrc` device
/// leg (priority 0) and an `audiotestsrc wave=silence` companion (priority 1) into
/// a manual `fallbackswitch`, then the shared `a_delay → encoder → parser → mux`
/// tail. The device leg starts active; the actuator drives the switch thereafter.
fn attach_device_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    device_id: &str,
    device: &str,
    branch: &NetworkAudioBranch,
    delay_ms: i32,
) -> Result<ProgramAudioBranch, EngineError> {
    let (encoder, parser) = make_audio_encode_pair(branch)?;
    let switch = make("fallbackswitch")?;
    switch.set_property("auto-switch", false);
    switch.set_property("timeout", DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000);
    pipeline
        .add(&switch)
        .map_err(|e| EngineError::Internal(format!("add audio fallbackswitch: {e}")))?;

    let alsasrc = make("alsasrc")?;
    alsasrc.set_property("device", device);
    pipeline
        .add(&alsasrc)
        .map_err(|e| EngineError::Internal(format!("add alsasrc: {e}")))?;
    let (device_head, device_pad) = build_audio_leg_chain(pipeline, &switch, 0)?;
    link(&alsasrc, &device_head)?;

    let silence = make_silence_source()?;
    pipeline
        .add(&silence)
        .map_err(|e| EngineError::Internal(format!("add silence source: {e}")))?;
    let (silence_head, silence_pad) = build_audio_leg_chain(pipeline, &switch, 1)?;
    link(&silence, &silence_head)?;

    switch.set_property("active-pad", &device_pad);
    build_program_audio_tail(pipeline, mux, &switch, &encoder, &parser)?;
    set_audio_delay_signed(pipeline, delay_ms);

    Ok(ProgramAudioBranch {
        pipeline: pipeline.clone(),
        switch,
        device_id: device_id.to_string(),
        device: device.to_string(),
        device_pad,
        silence_pad,
        device_head,
        alsasrc,
        active: AudioLeg::Device,
    })
}

/// Pre-flight whether `device` can be opened for capture, bounded. A busy/absent
/// device (or a missing `alsasrc`) is an ALSA `ResourceError`, which becomes the
/// typed `audio-device-unavailable:` start failure — never a silently audio-less
/// stream. `Ok(())` means the device opened and reached PLAYING.
fn probe_alsa_open(device: &str, timeout: Duration) -> Result<(), EngineError> {
    let pipeline = gst::Pipeline::new();
    let src = make("alsasrc")?;
    src.set_property("device", device);
    let sink = make("fakesink")?;
    sink.set_property("sync", false);
    sink.set_property("async", false);
    pipeline
        .add_many([&src, &sink])
        .map_err(|e| EngineError::Internal(format!("add alsa probe: {e}")))?;
    link(&src, &sink)?;

    let outcome = (|| {
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| audio_device_unavailable(device))?;
        let (res, cur, _) = pipeline.state(gst::ClockTime::from_mseconds(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        ));
        if res.is_ok() && cur == gst::State::Playing {
            return Ok(());
        }
        Err(audio_device_unavailable(device))
    })();
    let _ = pipeline.set_state(gst::State::Null);
    outcome
}

/// The typed, machine-stable audio-open failure — `cerastream.params.invalid`
/// with the stable `audio-device-unavailable:` prefix (the frozen `EngineError`
/// enum cannot gain a variant within the protocol major; the prefix is the wire
/// contract CeraUI matches on).
fn audio_device_unavailable(device: &str) -> EngineError {
    EngineError::ParamsInvalid(format!(
        "audio-device-unavailable: ALSA capture device '{device}' is busy or unavailable"
    ))
}

/// The session-owned actuator loop: poll the device leg's health every 250 ms and
/// drive the device⇄silence switch (failover to silence on starve, re-select the
/// device on recovery, rebuild the ALSA source while failed). Torn down with the
/// session via `stop`.
fn audio_actuator_loop(branch: Arc<Mutex<ProgramAudioBranch>>, stop: Arc<AtomicBool>) {
    let started = Instant::now();
    let mut actuator = AudioActuator::new();
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(250));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now_ms = started.elapsed().as_millis() as u64;
        let healthy = branch.lock().device_healthy();
        match actuator.poll(healthy, now_ms) {
            AudioAction::None => {}
            AudioAction::SelectSilence => branch.lock().select(AudioLeg::Silence),
            AudioAction::SelectDevice => branch.lock().select(AudioLeg::Device),
            AudioAction::RebuildDevice => {
                if let Err(e) = branch.lock().rebuild() {
                    eprintln!("audio device rebuild failed: {e}");
                }
            }
        }
    }
}

fn build_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: &gst::Caps,
    index: usize,
    pattern: &str,
) -> Result<gst::Pad, EngineError> {
    let src = make("videotestsrc")?;
    src.set_property("is-live", true);
    src.set_property_from_str("pattern", pattern);
    let convert = make("videoconvert")?;
    let scale = make("videoscale")?;
    let rate = make("videorate")?;
    let capsfilter = make("capsfilter")?;
    capsfilter.set_property("caps", caps);
    let queue = make("queue")?;

    let chain = [&src, &convert, &scale, &rate, &capsfilter, &queue];
    for e in chain {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add leg element: {err}")))?;
    }
    link(&src, &convert)?;
    link(&convert, &scale)?;
    link(&scale, &rate)?;
    link(&rate, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("fallbackswitch denied a sink pad".to_string()))?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("queue has no src pad".to_string()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link leg into switch: {e}")))?;
    Ok(sink_pad)
}

/// Meter the ≤2-frame switch gap: a buffer probe on the realized switcher's src
/// pad records the inter-buffer gap across a pending manual switch (the same
/// probe the hand-built terminal installed).
fn attach_switch_metrics(
    switch: &gst::Element,
    metrics: &Arc<Mutex<SwitchMetrics>>,
) -> Result<(), EngineError> {
    let switch_src = switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("fallbackswitch has no src pad".to_string()))?;
    let meter = Arc::clone(metrics);
    switch_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let now = Instant::now();
        let mut m = meter.lock();
        if let Some((target, pre)) = m.pending.take() {
            let _ = target;
            m.last_gap_ms = Some(now.duration_since(pre).as_secs_f64() * 1000.0);
        }
        m.last_buffer = Some(now);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

fn attach_appsink(
    sink: &gst::Element,
    transport: &Arc<dyn Transport>,
    liveness: Arc<FrameLiveness>,
    reconnect_request: Arc<AtomicBool>,
    origin: Instant,
    spool: Option<Arc<DiskSpool>>,
) -> Result<(), EngineError> {
    let appsink = sink
        .clone()
        .dynamic_cast::<gst_app::AppSink>()
        .map_err(|_| EngineError::Internal("program sink is not an AppSink".to_string()))?;
    appsink.set_property("emit-signals", false);
    appsink.set_property("sync", false);

    let tx = Arc::clone(transport);
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    if let Ok(map) = buffer.map_readable() {
                        if egress_chunk(
                            map.as_slice(),
                            tx.as_ref(),
                            spool.as_deref(),
                            &reconnect_request,
                        ) {
                            liveness.record(origin.elapsed().as_millis() as u64);
                        } else {
                            return Err(gst::FlowError::Error);
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

/// Pump the preview leg's H.264 appsink onto the shared preview bus: each buffer
/// becomes a [`PreviewEvent::Au`] carrying its keyframe flag (a non-`DELTA_UNIT`
/// buffer is a keyframe) and µs PTS. A send with no subscribers is dropped
/// (leaky preview semantics) — never an error on the streaming thread. When
/// `mse_src` is set (idle preview), the SAME Annex-B access unit is also pushed
/// into the standalone MSE muxer's `appsrc` so an MSE-tier client is served fMP4.
fn attach_preview_publisher(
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
fn select_idle_device<'a>(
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

/// Egress one encoded MPEG-TS chunk from the appsink, never blocking on disk I/O
/// beyond a single synchronous segment write (sub-ms for the tens-of-KB chunks
/// mpegtsmux emits to eMMC — cheaper than threading it off and the GStreamer
/// streaming thread stays the only writer, so the ordering is trivially correct):
///
///   * online (or no spool) — the common case, a single relaxed atomic load then
///     the unchanged `transport.send`;
///   * all links down (`is_engaged`) — divert the chunk to `/data` via
///     [`DiskSpool::try_spool`] instead of dropping it;
///   * a live send that fails — "all links down" detection: engage the ring,
///     divert THIS chunk, and signal the supervisor to reconnect.
///
/// Returns `true` when the appsink should report flow success (`Ok`) and record a
/// frame-liveness tick — true whenever the chunk was sent OR spooled, so the
/// watchdog sees the unit as alive-just-buffering. It is `false` only when a send
/// failed and there is no spool to absorb it (the legacy reconnect-and-error
/// path), so liveness stalls and the watchdog/systemd backstop owns recovery.
fn egress_chunk(
    chunk: &[u8],
    transport: &dyn Transport,
    spool: Option<&DiskSpool>,
    reconnect_request: &AtomicBool,
) -> bool {
    if let Some(s) = spool {
        if s.is_engaged() {
            match s.try_spool(chunk) {
                Ok(Some(_)) => return true,
                // Disengaged between the fast-path load and the lock (a drain just
                // caught up): the ring is empty, so fall through and send live.
                Ok(None) => {}
                Err(e) => {
                    eprintln!("spool write failed: {e}");
                    return true;
                }
            }
        }
    }
    if let Err(e) = transport.send(chunk) {
        eprintln!("transport send failed: {e}");
        reconnect_request.store(true, Ordering::Release);
        if let Some(s) = spool {
            s.set_engaged(true);
            let _ = s.try_spool(chunk);
            return true;
        }
        return false;
    }
    true
}

/// Map a transport `start` failure onto the reject reason the reconnect policy
/// classifies (permanent vs transient). `Connect` carries the SRT reject code
/// directly; every other failure shape is a transient local error (negative).
fn reconnect_reject_reason(err: &TransportError) -> i32 {
    match err {
        TransportError::Connect(reason) => *reason,
        TransportError::Send(_)
        | TransportError::Stats(_)
        | TransportError::Resolve(_)
        | TransportError::NotConnected
        | TransportError::NotImplemented(_) => -1,
    }
}

/// Length of one MPEG-TS transport packet (ISO/IEC 13818-1).
const TS_PACKET_LEN: usize = 188;
/// The TS sync byte that opens every transport packet.
const TS_SYNC_BYTE: u8 = 0x47;
/// `discontinuity_indicator` is bit 7 of the adaptation-field flags byte.
const TS_DISCONTINUITY_BIT: u8 = 0x80;
/// `adaptation_field_control` occupies bits 5-4 of TS byte 3; this masks them.
const TS_AFC_MASK: u8 = 0x30;
/// `adaptation_field_control == 0b11` — adaptation field followed by payload.
const TS_AFC_ADAPTATION_PLUS_PAYLOAD: u8 = 0x30;

/// Why an MPEG-TS discontinuity rewrite could not be applied to a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscontinuityError {
    /// Byte 0 was not the `0x47` sync byte — the buffer is not TS-aligned.
    NotSyncByte,
    /// `adaptation_field_control == 0b00` (reserved): no place to carry an
    /// adaptation field, so the bit cannot be expressed.
    ReservedAdaptationControl,
}

/// Set the adaptation-field `discontinuity_indicator` (ISO/IEC 13818-1) on one
/// 188-byte TS packet by rewriting its bytes in place — NOT via any GStreamer
/// buffer flag. If the packet already carries an adaptation field with a flags
/// byte, bit 7 of that flags byte is set. If it is payload-only, an adaptation
/// field is grown in place (length=1, flags=0x80) by pushing the payload right
/// two bytes (the last two payload bytes spill — acceptable for the single seam
/// packet); a zero-length adaptation field is grown one byte the same way.
fn set_discontinuity_indicator(packet: &mut [u8; TS_PACKET_LEN]) -> Result<(), DiscontinuityError> {
    if packet[0] != TS_SYNC_BYTE {
        return Err(DiscontinuityError::NotSyncByte);
    }
    match (packet[3] & TS_AFC_MASK) >> 4 {
        // 0b00 — reserved: no adaptation field can be carried.
        0b00 => Err(DiscontinuityError::ReservedAdaptationControl),
        // 0b01 — payload only: promote to adaptation+payload and insert a
        // [length, flags] pair at bytes [4,6), shifting the payload right two.
        0b01 => {
            packet.copy_within(4..TS_PACKET_LEN - 2, 6);
            packet[3] = (packet[3] & !TS_AFC_MASK) | TS_AFC_ADAPTATION_PLUS_PAYLOAD;
            packet[4] = 1;
            packet[5] = TS_DISCONTINUITY_BIT;
            Ok(())
        }
        // 0b10 / 0b11 — adaptation field already present at byte 4.
        _ => {
            if packet[4] == 0 {
                // Zero-length (a lone stuffing byte): grow to one and insert a
                // flags byte at [5], shifting the remainder right one.
                packet.copy_within(5..TS_PACKET_LEN - 1, 6);
                packet[4] = 1;
                packet[5] = TS_DISCONTINUITY_BIT;
            } else {
                packet[5] |= TS_DISCONTINUITY_BIT;
            }
            Ok(())
        }
    }
}

/// Rewrite the first TS packet of `chunk` to carry the adaptation-field
/// `discontinuity_indicator` (Task 30) so the downstream demuxer resets its
/// continuity/PTS expectations across the store-and-forward gap. Applied to
/// EXACTLY the first chunk of a replay; a malformed/short head is left unchanged.
fn mark_chunk_discontinuous(chunk: &mut [u8]) {
    if let Some(head) = chunk.get_mut(..TS_PACKET_LEN) {
        if let Ok(packet) = <&mut [u8; TS_PACKET_LEN]>::try_from(head) {
            if let Err(e) = set_discontinuity_indicator(packet) {
                eprintln!("spool drain: discontinuity rewrite skipped: {e:?}");
            }
        }
    }
}

/// How a single bounded drain batch ([`Engine::drain_tick`]) ended.
enum DrainBatch {
    /// The batch limit was hit with chunks still buffered — keep draining next tick.
    More,
    /// The ring caught up and the spool returned to live (replay complete).
    Done,
    /// A replay `transport.send` failed — re-buffer (the ring stays engaged) and
    /// re-request a reconnect.
    SendFailed,
    /// A spool read failed (disk error) — drop the rest of the ring and resume live.
    ReadFailed,
}

/// Chunks replayed per [`Engine::drain_tick`] call. Bounds the work one run-loop
/// iteration does so a large backlog drains across several ticks WITHOUT blocking
/// the loop long enough to starve the watchdog ping or SIGTERM handling. The
/// replayed buffers are the small TS chunks mpegtsmux emits, so a full batch is a
/// short burst of `transport.send`s on the recovered link.
const DRAIN_BATCH_CHUNKS: usize = 256;

/// The transport-reconnect arm the supervision loop drives after a send failure:
/// it borrows exactly what one `stop`→backoff→`start` episode needs and re-arms
/// frame liveness on success. The backoff/attempt policy itself stays in
/// `cerastream_transport::reconnect` (the ported [`ReconnectController`]).
struct ReconnectArm<'a> {
    transport: &'a Arc<dyn Transport>,
    cfg: &'a TransportConfig,
    controller: &'a mut ReconnectController,
    liveness: &'a FrameLiveness,
}

impl ReconnectArm<'_> {
    /// Drive one reconnect episode against `clock`. A successful reconnect records
    /// a liveness tick at `now_ms` so the watchdog stops withholding and the flow
    /// gets a fresh stall window; exhaustion or a permanent reject leaves liveness
    /// stalled so the watchdog/systemd path owns recovery.
    fn drive<C: Clock>(self, clock: &C, now_ms: u64) -> ReconnectOutcome {
        let transport = self.transport;
        let cfg = self.cfg;
        let outcome = drive_reconnect(self.controller, clock, || {
            transport.stop();
            transport
                .start(cfg)
                .map_err(|e| reconnect_reject_reason(&e))
        });
        if matches!(outcome, ReconnectOutcome::Reconnected { .. }) {
            self.liveness.record(now_ms);
        }
        outcome
    }
}

/// Wait briefly for the post-switch buffer so the switch gap is measured before
/// the IPC reply returns (the gap is reported on stderr for the E2E gate).
fn wait_switch_gap(metrics: &Arc<Mutex<SwitchMetrics>>) -> Option<f64> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        {
            let m = metrics.lock();
            if m.pending.is_none() {
                return m.last_gap_ms;
            }
        }
        if Instant::now() >= deadline {
            return metrics.lock().last_gap_ms;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[allow(clippy::too_many_arguments)]
fn bitrate_loop(
    transport: Arc<dyn Transport>,
    mut apply_bitrate: impl FnMut(u32),
    mut runner: BalancerRunner,
    max_bps: Arc<AtomicI32>,
    min_bps: i32,
    bus: Option<EventBus>,
    origin: Instant,
    stop: Arc<AtomicBool>,
) {
    let min_kbps = (min_bps / 1000).max(0) as u32;
    let interval = Duration::from_millis(20);
    let mut next = Instant::now() + interval;
    let mut last_pub = Instant::now();
    let mut last_max = max_bps.load(Ordering::Relaxed);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
        next += interval;

        let cur_max = max_bps.load(Ordering::Relaxed);
        if cur_max != last_max {
            runner.update_bounds(min_bps, cur_max);
            last_max = cur_max;
        }

        let Ok(ts) = transport.stats() else {
            continue;
        };
        let stats = LinkStats {
            rtt_ms: ts.rtt_ms,
            snd_buf: ts.send_buf_pkts.unwrap_or(0).max(0) as u64,
            send_rate_mbps: ts.send_rate_mbps,
            loss: ts.pkt_send_loss,
            ack_total: 0,
        };
        let (input, _warnings) = stats.into_balancer_input(origin.elapsed().as_millis() as u64);
        let out = runner.step(&input);
        let target_kbps = floor_bitrate_kbps((out.new_bitrate / 1000).max(0) as u32, min_kbps);
        apply_bitrate(target_kbps);

        if now.duration_since(last_pub) >= Duration::from_millis(1000) {
            last_pub = now;
            if let Some(bus) = &bus {
                bus.publish(Event::SrtStats {
                    seq: 0,
                    rtt_ms: ts.rtt_ms,
                    send_buffer: i64::from(ts.send_buf_pkts.unwrap_or(0)),
                    pkt_loss: ts.pkt_send_loss.unwrap_or(0) as f64,
                });
                bus.publish(Event::Bitrate {
                    seq: 0,
                    current_bitrate: target_kbps,
                    max_bitrate: (cur_max / 1000).max(0) as u32,
                });
            }
        }
    }
}

fn bus_loop(gst_bus: gst::Bus, bus: Option<EventBus>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let Some(msg) = gst_bus.timed_pop(gst::ClockTime::from_mseconds(200)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Error(err) => {
                eprintln!("pipeline error: {} ({:?})", err.error(), err.debug());
                if let Some(bus) = &bus {
                    bus.publish(Event::Error {
                        seq: 0,
                        code: ProcessErrorCode::CaptureVideoError,
                        source: ProcessErrorSource::Engine,
                        reason: Some(err.error().to_string()),
                    });
                }
            }
            // End-of-stream: the active source ended (capture unplugged, ingest
            // drained, upstream EOS). Surface it as a terminal status so subscribers
            // stop waiting on a feed that produces no further frames. Emit-only —
            // teardown/reconnect stays the supervisor's call (ADR-0002).
            gst::MessageView::Eos(_) => {
                eprintln!("pipeline EOS: active source ended");
                if let Some(bus) = &bus {
                    bus.publish(Event::status(StreamState::Idle, false, None));
                }
            }
            _ => {}
        }
    }
}

fn kbps_to_bps_i32(kbps: u32) -> i32 {
    i32::try_from(u64::from(kbps) * 1000).unwrap_or(i32::MAX)
}

fn bitrate_config(
    cfg: &Config,
    min_kbps: u32,
    max_kbps: u32,
    algo: BalancerAlgorithm,
) -> BitrateConfig {
    BitrateConfig {
        min_bitrate: min_kbps as i32,
        max_bitrate: max_kbps as i32,
        balancer: match algo {
            BalancerAlgorithm::Adaptive => BalancerKind::Adaptive,
            BalancerAlgorithm::Fixed => BalancerKind::Fixed,
            BalancerAlgorithm::Aimd => BalancerKind::Aimd,
        },
        srt_latency: cfg.srt.latency as i32,
        adaptive: AdaptiveConfig {
            incr_step: cfg.adaptive.incr_step as i32,
            decr_step: cfg.adaptive.decr_step as i32,
            incr_interval: cfg.adaptive.incr_interval as i32,
            decr_interval: cfg.adaptive.decr_interval as i32,
            loss_threshold: cfg.adaptive.loss_threshold,
        },
        aimd: AimdConfig {
            incr_step: cfg.aimd.incr_step as i32,
            decr_mult: cfg.aimd.decr_mult,
            incr_interval: cfg.aimd.incr_interval as i32,
            decr_interval: cfg.aimd.decr_interval as i32,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use cerastream_core::config::Config;
    use cerastream_core::graph::{
        self, AudioCodec, EncodeSpec, Overrides, PlatformProfile, Resolution, Role, SourceKind,
        VideoCodec,
    };
    use cerastream_core::sources::InputKind;
    use cerastream_core::sources::{
        CapsEntry, CapsSummary, DeviceRegistry, DiscoveredDevice, NullSink, PlatformHints,
    };
    use cerastream_hal::{BitrateUnit, HardwareKind};
    use cerastream_ipc::engine::EngineControl;
    use cerastream_ipc::error::EngineError;
    use cerastream_ipc::messages::{
        BalancerAlgorithm, BitrateConfig as IpcBitrate, BitrateControl, CaptureDeviceKind,
        InputMode, PreviewAvailability, ReloadConfigParams, SetBitrateParams, SrtConfig,
        StartParams, StreamState, SwitchInputParams, VideoCodec as WireVideoCodec,
        VideoPassthrough,
    };
    use cerastream_ipc::EventBus;
    use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use tokio::sync::Notify;

    use super::{
        build_encode_tail_spec, classify_gop, decide_passthrough, default_video_codec,
        detect_hardware_kind, device_capture_kind, driver_is_hdmi_rx, encoder_bitrate_property,
        encoder_bitrate_unit, hardware_override_warning, leg_output_caps, libuvc_matched_kind,
        resolve_hardware_kind, resolve_overrides, resolve_session_encode, resolve_video_codec,
        resolved_encode_wire, select_idle_device, source_kind_from_pipeline, splice_preview,
        static_passthrough_eligibility, streaming_status, video_codec_label, ActiveEncode, Engine,
        Event, GopProbe, HardwareProbes, IdleBuildOutcome, IdlePreviewBuilder, LegControl,
        PassthroughDecision, PassthroughIneligible, PreviewActivation, PreviewLegSpec,
        PreviewSourceFailure, ResolvedEncode, Session, SessionFactory, SharedPreviewLeg,
        GOP_PROBE_MAX, OUTPUT_CAPS,
    };

    /// A registry holding `device` as a committed entry, hardware-free: a
    /// zero-debounce window so a single observe+flush commits immediately.
    fn registry_with(device: DiscoveredDevice) -> DeviceRegistry {
        registry_with_devices(vec![device])
    }

    fn registry_with_devices(devices: Vec<DiscoveredDevice>) -> DeviceRegistry {
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = Instant::now();
        for device in devices {
            registry.observe_added(device, now);
        }
        registry.flush(now);
        registry
    }

    /// Observable hooks the lifecycle tests share: a `transport.stop()` counter
    /// (proof a committed session was actually torn down), a controllable connect
    /// delay so `start`'s offloaded connect stays in flight while the test probes
    /// concurrency, an entry signal, and an overlap flag a teardown sets if it ever
    /// runs while the connect is still mid-flight.
    struct SpyTransport {
        stopped: Arc<AtomicUsize>,
        connect_delay: Duration,
        in_connect: Arc<AtomicBool>,
        connect_started: Arc<Notify>,
        overlap: Arc<AtomicBool>,
    }

    impl Transport for SpyTransport {
        fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
            self.in_connect.store(true, Ordering::SeqCst);
            self.connect_started.notify_one();
            if !self.connect_delay.is_zero() {
                std::thread::sleep(self.connect_delay);
            }
            self.in_connect.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            Ok(payload.len())
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            // Err every tick keeps the bitrate loop off the fake (`identity`)
            // encoder, which has no `bitrate` property.
            Err(TransportError::NotConnected)
        }
        fn stop(&self) {
            if self.in_connect.load(Ordering::SeqCst) {
                self.overlap.store(true, Ordering::SeqCst);
            }
            self.stopped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The shared atomics a test reads after driving the engine, plus a factory
    /// that builds `start`'s session around a [`SpyTransport`] carrying them.
    struct LifecycleProbe {
        stopped: Arc<AtomicUsize>,
        in_connect: Arc<AtomicBool>,
        connect_started: Arc<Notify>,
        overlap: Arc<AtomicBool>,
    }

    fn lifecycle_probe(connect_delay: Duration) -> (LifecycleProbe, Arc<SessionFactory>) {
        let stopped = Arc::new(AtomicUsize::new(0));
        let in_connect = Arc::new(AtomicBool::new(false));
        let connect_started = Arc::new(Notify::new());
        let overlap = Arc::new(AtomicBool::new(false));
        let probe = LifecycleProbe {
            stopped: Arc::clone(&stopped),
            in_connect: Arc::clone(&in_connect),
            connect_started: Arc::clone(&connect_started),
            overlap: Arc::clone(&overlap),
        };
        let factory: Arc<SessionFactory> = Arc::new(move || {
            let transport: Arc<dyn Transport> = Arc::new(SpyTransport {
                stopped: Arc::clone(&stopped),
                connect_delay,
                in_connect: Arc::clone(&in_connect),
                connect_started: Arc::clone(&connect_started),
                overlap: Arc::clone(&overlap),
            });
            Ok(Session::fake(transport))
        });
        (probe, factory)
    }

    fn race_start_params() -> StartParams {
        StartParams {
            pipeline: "generic_test_pattern".to_string(),
            srt: SrtConfig {
                host: "127.0.0.1".to_string(),
                port: 9000,
                streamid: None,
                latency_ms: 200,
                latency_max_ms: None,
                reduced_packet_size: None,
                fec: None,
                receiver_supports_fec: false,
            },
            bitrate: IpcBitrate {
                min_bitrate: 500,
                max_bitrate: 6000,
                balancer: BalancerAlgorithm::Adaptive,
            },
            input_id: None,
            codec: None,
            resolution: None,
            framerate: None,
            audio: None,
            video_passthrough: None,
        }
    }

    fn encoder_factory(resolved: &ResolvedEncode) -> String {
        let idx = resolved
            .base
            .role_index(Role::Encoder)
            .expect("graph builder produced an encoder");
        resolved.base.elements[idx].factory.clone()
    }

    #[test]
    fn codec_field_selects_hw_encoder_per_resolved_platform() {
        let h264 = [
            (HardwareKind::Rk3588, "mpph264enc"),
            (HardwareKind::N100, "qsvh264enc"),
            (HardwareKind::Jetson, "nvv4l2h264enc"),
            (HardwareKind::Generic, "x264enc"),
        ];
        for (platform, expected) in h264 {
            let mut params = race_start_params();
            params.codec = Some(WireVideoCodec::H264);
            let resolved = resolve_session_encode(platform, &params).expect("h264 encode resolves");
            assert_eq!(encoder_factory(&resolved), expected, "{platform:?} h264");
        }

        let hw_h265 = [
            (HardwareKind::Rk3588, "mpph265enc"),
            (HardwareKind::N100, "qsvh265enc"),
            (HardwareKind::Jetson, "nvv4l2h265enc"),
        ];
        for (platform, expected) in hw_h265 {
            let mut params = race_start_params();
            params.codec = Some(WireVideoCodec::H265);
            let resolved = resolve_session_encode(platform, &params).expect("h265 encode resolves");
            assert_eq!(encoder_factory(&resolved), expected, "{platform:?} h265");
        }
    }

    #[test]
    fn encoder_bitrate_property_is_the_real_gobject_name_per_platform() {
        // The bitrate loop `set_property`s this name every tick. RK3588's `mpp*`
        // encoders expose `bps`; every other platform uses `bitrate`. A hardcoded
        // `"bitrate"` silently no-ops on RK3588 (mpph26xenc has no such property).
        let expected: &[(HardwareKind, &str)] = &[
            (HardwareKind::Rk3588, "bps"),
            (HardwareKind::N100, "bitrate"),
            (HardwareKind::Generic, "bitrate"),
        ];
        for (platform, property) in expected {
            assert_eq!(
                encoder_bitrate_property(*platform, VideoCodec::H264),
                *property,
                "{platform:?} h264"
            );
        }
        for platform in [HardwareKind::Rk3588, HardwareKind::N100] {
            let want = if platform == HardwareKind::Rk3588 {
                "bps"
            } else {
                "bitrate"
            };
            assert_eq!(
                encoder_bitrate_property(platform, VideoCodec::H265),
                want,
                "{platform:?} h265"
            );
        }
    }

    #[test]
    fn resolution_framerate_overrides_reach_leg_caps_via_config_mapping() {
        let mut params = race_start_params();
        params.resolution = Some("1920x1080".to_string());
        params.framerate = Some(29.97);
        let overrides = resolve_overrides(&params).expect("supported res/fps");
        let caps = leg_output_caps(&overrides);
        assert!(caps.contains("width=1920"), "{caps}");
        assert!(caps.contains("height=1080"), "{caps}");
        assert!(
            caps.contains("framerate=7013/234"),
            "29.97 lands as the exact corpus fraction: {caps}"
        );

        let mut params = race_start_params();
        params.framerate = Some(59.94);
        let overrides = resolve_overrides(&params).expect("supported fps");
        assert!(
            leg_output_caps(&overrides).contains("framerate=60000/1001"),
            "59.94 lands as 60000/1001"
        );
    }

    #[test]
    fn unsupported_resolution_or_framerate_is_typed_params_invalid() {
        let mut params = race_start_params();
        params.resolution = Some("1024x768".to_string());
        assert!(matches!(
            resolve_overrides(&params),
            Err(EngineError::ParamsInvalid(_))
        ));

        let mut params = race_start_params();
        params.framerate = Some(24.0);
        match resolve_overrides(&params) {
            Err(EngineError::ParamsInvalid(_)) => {}
            other => panic!("expected ParamsInvalid, got {other:?}"),
        }
    }

    #[test]
    fn absent_encode_fields_keep_prior_defaults() {
        assert_eq!(leg_output_caps(&Overrides::default()), OUTPUT_CAPS);
        assert_eq!(
            default_video_codec(PlatformProfile::Generic),
            VideoCodec::H264
        );
        let resolved = resolve_session_encode(HardwareKind::Generic, &race_start_params())
            .expect("generic default encode resolves");
        assert_eq!(
            encoder_factory(&resolved),
            "x264enc",
            "generic default encoder stays x264enc"
        );
        assert_eq!(
            encoder_bitrate_unit(&resolved.base),
            BitrateUnit::KilobitsPerSecond
        );
    }

    #[test]
    fn active_encode_wire_reflects_resolved_codec_and_dimensions() {
        let mut params = race_start_params();
        params.codec = Some(WireVideoCodec::H264);
        let resolved =
            resolve_session_encode(HardwareKind::Generic, &params).expect("h264 resolves");
        assert_eq!(
            video_codec_label(resolved.video),
            "h264",
            "reports the resolved codec, not the request"
        );
        assert_eq!(
            resolved_encode_wire(&resolved.overrides),
            ("640x480".to_string(), 30.0),
            "no override → the realized leg-caps default is reported"
        );

        let mut params = race_start_params();
        params.codec = Some(WireVideoCodec::H265);
        params.resolution = Some("1920x1080".to_string());
        params.framerate = Some(29.97);
        let resolved =
            resolve_session_encode(HardwareKind::Rk3588, &params).expect("h265 resolves");
        assert_eq!(video_codec_label(resolved.video), "h265");
        let (res, fps) = resolved_encode_wire(&resolved.overrides);
        assert_eq!(res, "1920x1080", "override reported via config_mapping");
        assert!((fps - 29.97).abs() < f64::EPSILON, "override fps {fps}");
    }

    #[test]
    fn streaming_status_carries_active_encode_payload() {
        let ae = ActiveEncode {
            codec: "h265".to_string(),
            resolution: "1920x1080".to_string(),
            framerate: 29.97,
            active_input: Some("b".to_string()),
            decoder: Some("mppvideodec".to_string()),
            input_codec: Some("h264".to_string()),
            passthrough: Some(false),
            gop_probe_outcome: Some("skipped".to_string()),
            gop_probe_ms: None,
            frames_emitted: Some(42),
            pipeline_playing: Some(true),
        };
        match streaming_status(Some("b".to_string()), "balanced".to_string(), ae.clone()) {
            Event::Status {
                state,
                streaming,
                active_input,
                active_profile,
                active_encode,
                ..
            } => {
                assert_eq!(state, StreamState::Streaming);
                assert!(streaming);
                assert_eq!(active_input.as_deref(), Some("b"));
                assert_eq!(active_profile.as_deref(), Some("balanced"));
                assert_eq!(active_encode, Some(ae));
            }
            other => panic!("expected a streaming Status, got {other:?}"),
        }
    }

    #[test]
    fn generic_h265_is_typed_reject_not_silent_h264() {
        let mut params = race_start_params();
        params.codec = Some(WireVideoCodec::H265);
        match resolve_session_encode(HardwareKind::Generic, &params) {
            Err(EngineError::ParamsInvalid(msg)) => {
                assert!(msg.contains("generic"), "reason names the platform: {msg}");
                assert!(msg.contains("h265"), "reason names the codec: {msg}");
            }
            other => panic!("expected ParamsInvalid for Generic+H265, got {other:?}"),
        }
    }

    #[test]
    fn pipeline_reverse_map_resolves_aliases_and_typed_rejects_garbage() {
        for alias in ["", "test", "test_pattern", "generic_test_pattern"] {
            assert_eq!(
                source_kind_from_pipeline(alias).unwrap(),
                SourceKind::TestPattern,
                "{alias}"
            );
        }
        assert_eq!(source_kind_from_pipeline("hdmi").unwrap(), SourceKind::Hdmi);
        assert_eq!(
            source_kind_from_pipeline("libuvc_h264").unwrap(),
            SourceKind::LibuvcH264
        );
        assert!(matches!(
            source_kind_from_pipeline("totally-bogus-id"),
            Err(EngineError::ParamsInvalid(_))
        ));
    }

    #[test]
    fn wire_codec_maps_1to1_and_defaults_by_platform() {
        assert_eq!(
            resolve_video_codec(Some(WireVideoCodec::H264), PlatformProfile::Rk3588),
            VideoCodec::H264
        );
        assert_eq!(
            resolve_video_codec(Some(WireVideoCodec::H265), PlatformProfile::Rk3588),
            VideoCodec::H265
        );
        assert_eq!(
            resolve_video_codec(None, PlatformProfile::Generic),
            VideoCodec::H264
        );
        assert_eq!(
            resolve_video_codec(None, PlatformProfile::Rk3588),
            VideoCodec::H265
        );
    }

    #[test]
    fn encode_tail_spec_uses_codec_parser_and_preserves_terminal_shape() {
        let generic = resolve_session_encode(HardwareKind::Generic, &race_start_params()).unwrap();
        let tail = build_encode_tail_spec(&generic.base, generic.video).unwrap();
        let factories: Vec<&str> = tail.elements.iter().map(|e| e.factory.as_str()).collect();
        for expected in [
            "fallbackswitch",
            "queue",
            "h264parse",
            "mpegtsmux",
            "appsink",
        ] {
            assert!(factories.contains(&expected), "tail missing {expected}");
        }
        let enc = &tail.elements[tail.role_index(Role::Encoder).unwrap()];
        assert!(
            enc.props
                .iter()
                .any(|(k, v)| k == "tune" && v == "zerolatency"),
            "x264enc keeps the live zerolatency tuning"
        );
        let mux = &tail.elements[tail.role_index(Role::Mux).unwrap()];
        assert!(
            mux.props.iter().any(|(k, v)| k == "alignment" && v == "7"),
            "mpegtsmux keeps alignment=7 for SRT payload sizing"
        );

        let mut params = race_start_params();
        params.codec = Some(WireVideoCodec::H265);
        let rk = resolve_session_encode(HardwareKind::Rk3588, &params).unwrap();
        let tail = build_encode_tail_spec(&rk.base, rk.video).unwrap();
        let factories: Vec<&str> = tail.elements.iter().map(|e| e.factory.as_str()).collect();
        assert!(factories.contains(&"h265parse"), "h265 tail uses h265parse");
        assert_eq!(
            encoder_bitrate_unit(&rk.base),
            BitrateUnit::BitsPerSecond,
            "rk3588 hardware encoder is bps-unit (venc_bps)"
        );
    }

    /// C4 (a): while a `start()` is parked in its offloaded connect, an unrelated
    /// `list-devices` RPC must stay answerable and return promptly — the proof the
    /// blocking handshake no longer occupies the async worker. Pre-C4 the connect
    /// ran inline on the worker driving `start`, starving co-scheduled RPCs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn long_start_does_not_block_list_devices() {
        if gstreamer::init().is_err() {
            eprintln!("SKIP long_start_does_not_block_list_devices: gstreamer init failed");
            return;
        }
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        let (probe, factory) = lifecycle_probe(Duration::from_millis(500));
        engine.set_test_session_factory(factory);

        let start_engine = Arc::clone(&engine);
        let start_task = tokio::spawn(async move { start_engine.start(race_start_params()).await });

        probe.connect_started.notified().await;
        assert!(
            !start_task.is_finished(),
            "start finished before the connect window — test cannot observe concurrency",
        );

        let probe_at = Instant::now();
        let listed = engine.list_devices(None).await.expect("list-devices ok");
        let waited = probe_at.elapsed();

        assert!(listed.devices.is_empty());
        assert!(
            waited < Duration::from_millis(200),
            "list-devices waited {waited:?} behind the in-flight start connect",
        );
        assert!(
            !start_task.is_finished(),
            "start completed before list-devices returned — connect was not concurrent",
        );

        let started = start_task.await.expect("start task joined");
        assert!(started.is_ok(), "start should still complete: {started:?}");
        engine.stop(None).await.expect("stop ok");
    }

    /// C4 (b): a `stop()` issued while `start()` is parked in its offloaded connect
    /// must NOT interleave — the `lifecycle` mutex makes stop wait out the whole
    /// start, then tear the committed session down. Without it stop sees the
    /// transient `session: None`, no-ops to Idle, and the late commit is orphaned
    /// (`stopped` == 0).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn start_and_stop_blocking_sections_cannot_interleave() {
        if gstreamer::init().is_err() {
            eprintln!("SKIP start_and_stop_blocking_sections_cannot_interleave: gst init failed");
            return;
        }
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        let (probe, factory) = lifecycle_probe(Duration::from_millis(300));
        engine.set_test_session_factory(factory);

        let start_engine = Arc::clone(&engine);
        let start_task = tokio::spawn(async move { start_engine.start(race_start_params()).await });

        probe.connect_started.notified().await;
        let stopped = engine.stop(None).await.expect("stop ok");
        assert_eq!(stopped.state, StreamState::Idle);

        let started = start_task.await.expect("start task joined");
        assert!(started.is_ok(), "start should still complete: {started:?}");

        {
            let inner = engine.inner.lock();
            assert!(inner.session.is_none(), "a live session survived stop");
            assert_eq!(inner.state, StreamState::Idle);
        }
        assert_eq!(
            probe.stopped.load(Ordering::SeqCst),
            1,
            "stop did not tear down the session start committed (orphaned)",
        );
        assert!(
            !probe.overlap.load(Ordering::SeqCst),
            "stop's teardown interleaved with start's in-flight connect",
        );
        assert!(
            !probe.in_connect.load(Ordering::SeqCst),
            "connect still marked in-flight after both calls settled",
        );
    }

    #[tokio::test]
    async fn list_devices_maps_registry_device_with_media_type() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let device =
            DiscoveredDevice::video("HDMI Capture", "/dev/video0").with_caps_entries(vec![
                CapsEntry::new("video/x-h265")
                    .dims(1920, 1080)
                    .framerate("30/1"),
            ]);
        *engine.device_registry.lock().unwrap() = registry_with(device);

        let result = engine.list_devices(None).await.expect("list-devices ok");

        assert_eq!(result.devices.len(), 1);
        let dev = &result.devices[0];
        assert_eq!(dev.input_id, "/dev/video0");
        assert_eq!(dev.device_path, "/dev/video0");
        let caps = dev.caps.as_ref().expect("caps present");
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].media_type.as_deref(), Some("video/x-h265"));
        assert_eq!(caps[0].width, Some(1920));
        assert_eq!(caps[0].height, Some(1080));
        assert_eq!(caps[0].framerate.as_deref(), Some("30/1"));
    }

    #[tokio::test]
    async fn list_devices_empty_registry_returns_empty() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let result = engine.list_devices(None).await.expect("list-devices ok");
        assert!(result.devices.is_empty());
    }

    /// A UVC capture dongle whose PRODUCT STRING contains "HDMI" (e.g. a RØDE
    /// HDMI-to-USB-C or an Elgato Cam Link) must be classified by its probed media
    /// type / kernel driver — NEVER promoted to the `Hdmi` family by a name
    /// heuristic. `Hdmi` denotes the SoC's dedicated hdmirx port ONLY (see
    /// [`device_capture_kind`] / [`driver_is_hdmi_rx`]). Regression lock for the
    /// capability-first-live-experience truthfulness contract (Todo 8).
    #[test]
    fn uvc_dongle_named_hdmi_is_never_classified_hdmi() {
        // A USB-attached capture dongle: kernel driver `uvcvideo`, NOT the SoC's
        // hdmirx driver — regardless of what its marketing name says.
        let uvc_hints = || PlatformHints {
            driver: Some("uvcvideo".to_string()),
            ..PlatformHints::default()
        };

        // 1. RØDE HDMI-to-USB-C delivers hardware H.264 → uvc_h264, not hdmi.
        let h264 = DiscoveredDevice::video("RØDE HDMI-to-USB-C", "/dev/video0")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-h264")
                .dims(1920, 1080)
                .framerate("30/1")]))
            .with_hints(uvc_hints());
        assert_eq!(device_capture_kind(&h264), CaptureDeviceKind::UvcH264);

        // 2. A UVC dongle delivering H.265 → uvc_h265.
        let h265 = DiscoveredDevice::video("Generic HDMI Capture", "/dev/video1")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-h265")]))
            .with_hints(uvc_hints());
        assert_eq!(device_capture_kind(&h265), CaptureDeviceKind::UvcH265);

        // 3. A UVC dongle delivering MJPEG → mjpeg.
        let mjpeg = DiscoveredDevice::video("HDMI To USB 2.0 Video", "/dev/video2")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("image/jpeg")]))
            .with_hints(uvc_hints());
        assert_eq!(device_capture_kind(&mjpeg), CaptureDeviceKind::Mjpeg);

        // 4. An Elgato Cam Link-style raw-YUY2 USB dongle (name says HDMI, driver
        //    is `uvcvideo` NOT hdmirx) → camlink, never hdmi.
        let raw = DiscoveredDevice::video("Cam Link 4K (HDMI)", "/dev/video3")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-raw")]))
            .with_hints(uvc_hints());
        assert_eq!(device_capture_kind(&raw), CaptureDeviceKind::Camlink);

        // 5. A raw USB dongle with NO driver hint at all still must not become hdmi
        //    off its name — an unknown driver defaults away from the SoC port.
        let raw_no_hint = DiscoveredDevice::video("HDMI Capture", "/dev/video4")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-raw")]));
        assert_eq!(
            device_capture_kind(&raw_no_hint),
            CaptureDeviceKind::Camlink
        );
    }

    /// The ONLY device that classifies `Hdmi` is the SoC's dedicated hdmirx port —
    /// identified by its KERNEL DRIVER (`rk_hdmirx` / `hdmirx` / `hdmi_rx`), never
    /// by its display name. Complements
    /// [`uvc_dongle_named_hdmi_is_never_classified_hdmi`] from the other side.
    #[test]
    fn only_soc_hdmirx_kernel_driver_classifies_hdmi() {
        for driver in ["rk_hdmirx", "hdmirx", "rockchip-hdmi_rx"] {
            let dev = DiscoveredDevice::video("HDMI", "/dev/hdmirx")
                .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-raw")
                    .dims(1920, 1080)
                    .framerate("60/1")]))
                .with_hints(PlatformHints {
                    driver: Some(driver.to_string()),
                    ..PlatformHints::default()
                });
            assert!(driver_is_hdmi_rx(&dev), "driver {driver:?} marks hdmirx");
            assert_eq!(
                device_capture_kind(&dev),
                CaptureDeviceKind::Hdmi,
                "the SoC hdmirx port (driver {driver:?}) is the only Hdmi source"
            );
        }

        // A `uvcvideo`-driven node named "HDMI" is NOT the SoC hdmirx port.
        let uvc = DiscoveredDevice::video("HDMI", "/dev/video0").with_hints(PlatformHints {
            driver: Some("uvcvideo".to_string()),
            ..PlatformHints::default()
        });
        assert!(!driver_is_hdmi_rx(&uvc));
    }

    /// The full `list-devices` wire path: the engine-typed `kind` field advertised
    /// for an HDMI-named UVC dongle is `uvc_h264`, proving the name never leaks into
    /// the family the whole discovery → map_device → wire chain produces (Todo 8).
    #[tokio::test]
    async fn list_devices_kind_for_hdmi_named_uvc_dongle_is_uvc_h264() {
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        let device = DiscoveredDevice::video("RØDE HDMI-to-USB-C", "/dev/video0")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-h264")
                .dims(1920, 1080)
                .framerate("30/1")]))
            .with_hints(PlatformHints {
                driver: Some("uvcvideo".to_string()),
                ..PlatformHints::default()
            });
        *engine.device_registry.lock().unwrap() = registry_with(device);

        let result = engine.list_devices(None).await.expect("list-devices ok");
        assert_eq!(result.devices.len(), 1);
        assert_eq!(
            result.devices[0].kind,
            Some(CaptureDeviceKind::UvcH264),
            "an HDMI-named UVC dongle is uvc_h264 on the wire, never hdmi"
        );
    }

    /// The get-capabilities `sources[]` an RK3588 engine advertises must report
    /// `supports_audio: true` for both `rtmp` and `srt`: a network publish carries
    /// its OWN muxed audio (RTMP `flvdemux` exposes an audio pad; the SRT loopback
    /// re-ingest `decodebin` demuxes A/V), so the caps must say so truthfully (Todo 8).
    #[tokio::test]
    async fn get_capabilities_network_sources_advertise_embedded_audio() {
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        let caps = engine
            .get_capabilities()
            .await
            .expect("get-capabilities ok");
        for id in ["rtmp", "srt"] {
            let src = caps
                .sources
                .iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| panic!("rk3588 caps must advertise the {id} source"));
            assert!(
                src.supports_audio,
                "network source {id} carries embedded/muxed audio and must advertise it"
            );
        }
    }

    /// `get-capabilities` echoes the resolved hardware kind for every
    /// [`HardwareKind`], and reports `source: "detected"` when no
    /// `[platform].hardware` override is configured — the additive fields CeraUI's
    /// hardware-identity provider consumes over the live socket.
    #[tokio::test]
    async fn get_capabilities_reports_detected_hardware_kind_for_each_kind() {
        for platform in [
            HardwareKind::Rk3588,
            HardwareKind::Jetson,
            HardwareKind::N100,
            HardwareKind::Generic,
        ] {
            let engine = Engine::new(Config::default(), platform);
            let caps = engine
                .get_capabilities()
                .await
                .expect("get-capabilities ok");
            assert_eq!(
                caps.platform.hardware_kind.as_deref(),
                Some(platform.as_str()),
                "hardware_kind mirrors the resolved platform"
            );
            assert_eq!(
                caps.platform.source.as_deref(),
                Some("detected"),
                "a default config resolves the kind by auto-detection"
            );
        }
    }

    /// When `[platform].hardware` pins the kind, `get-capabilities` reports
    /// `source: "override"` — so a forced profile is distinguishable on the wire
    /// from an auto-detected one.
    #[tokio::test]
    async fn get_capabilities_reports_override_source_when_config_pins_hardware() {
        let engine = Engine::new(cfg_with_hardware("rk3588"), HardwareKind::Rk3588);
        let caps = engine
            .get_capabilities()
            .await
            .expect("get-capabilities ok");
        assert_eq!(caps.platform.hardware_kind.as_deref(), Some("rk3588"));
        assert_eq!(caps.platform.source.as_deref(), Some("override"));
    }

    /// A fake v4l2 enumerator standing in for the ioctl chain the GStreamer v4l2
    /// provider drives on a real device: `VIDIOC_ENUM_FMT` (one media type) →
    /// `VIDIOC_ENUM_FRAMESIZES` (`sizes`) → `VIDIOC_ENUM_FRAMEINTERVALS`
    /// (`intervals`). It yields one [`CapsEntry`] per size — exactly the
    /// per-structure shape the monitor hands the engine — so the projection under
    /// test runs against realistic enumerated modes without any hardware.
    fn fake_v4l2_enumerate(
        media_type: &str,
        sizes: &[(u32, u32)],
        intervals: &[&str],
    ) -> CapsEntry {
        let mut entry = CapsEntry::new(media_type);
        for &(w, h) in sizes {
            entry = entry.dims(w, h);
        }
        for fr in intervals {
            entry = entry.framerate(fr);
        }
        entry
    }

    /// Tier-2 caps population from an enumerated device: 2 sizes × 2 intervals of
    /// one media type project into the full 4-mode `caps[]` cross-product, each
    /// carrying the correct media type — the real per-mode data, not a single
    /// headline summary row. Prints the populated payload for the evidence file.
    #[tokio::test]
    async fn list_devices_populates_caps_from_v4l2_enumeration() {
        let sizes = [(1920, 1080), (1280, 720)];
        let intervals = ["60/1", "30/1"];
        let entries = vec![
            fake_v4l2_enumerate("video/x-h265", &[sizes[0]], &intervals),
            fake_v4l2_enumerate("video/x-h265", &[sizes[1]], &intervals),
        ];

        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let device =
            DiscoveredDevice::video("UVC HDMI Capture", "/dev/video0").with_caps_entries(entries);
        *engine.device_registry.lock().unwrap() = registry_with(device);

        let result = engine.list_devices(None).await.expect("list-devices ok");
        let dev = &result.devices[0];
        let caps = dev.caps.as_ref().expect("caps present");

        println!(
            "EVIDENCE list-devices caps[] payload:\n{}",
            serde_json::to_string_pretty(&result).expect("serialize list-devices result")
        );

        assert_eq!(caps.len(), 4, "2 sizes × 2 intervals → 4 enumerated modes");
        assert!(
            caps.iter()
                .all(|c| c.media_type.as_deref() == Some("video/x-h265")),
            "every enumerated mode carries its media type"
        );
        let modes: Vec<(Option<u32>, Option<u32>, Option<&str>)> = caps
            .iter()
            .map(|c| (c.width, c.height, c.framerate.as_deref()))
            .collect();
        for &(w, h) in &sizes {
            for fr in &intervals {
                assert!(
                    modes.contains(&(Some(w), Some(h), Some(fr))),
                    "missing enumerated mode {w}x{h}@{fr}"
                );
            }
        }
    }

    /// A device whose enumeration yielded nothing (a broken/slow node the monitor
    /// probed to empty caps) is emitted WITHOUT caps — never dropped, never an
    /// error — and a healthy device in the SAME registry still reports its full
    /// enumerated modes. One device's failure cannot suppress the others.
    #[tokio::test]
    async fn list_devices_failed_enumeration_emits_no_caps_and_spares_others() {
        let healthy =
            DiscoveredDevice::video("Healthy UVC", "/dev/video0").with_caps_entries(vec![
                fake_v4l2_enumerate("image/jpeg", &[(1280, 720)], &["30/1", "60/1"]),
            ]);
        let broken = DiscoveredDevice::video("Broken Capture", "/dev/video1");

        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        *engine.device_registry.lock().unwrap() = registry_with_devices(vec![healthy, broken]);

        let result = engine.list_devices(None).await.expect("list-devices ok");
        let by_path = |p: &str| {
            result
                .devices
                .iter()
                .find(|d| d.device_path == p)
                .unwrap_or_else(|| panic!("device {p} present"))
        };

        assert_eq!(result.devices.len(), 2, "both devices are listed");
        assert_eq!(
            by_path("/dev/video0")
                .caps
                .as_ref()
                .expect("healthy device keeps its caps")
                .len(),
            2,
            "the healthy device still enumerates 1 size × 2 intervals",
        );
        assert!(
            by_path("/dev/video1").caps.is_none(),
            "the failed device is emitted with caps: None, not an error",
        );
    }

    /// The per-device mode list is bounded so a pathological device advertising a
    /// huge enumeration can never bloat the wire payload (or slow the projection
    /// of the OTHER devices).
    #[tokio::test]
    async fn list_devices_bounds_caps_per_device() {
        let intervals: Vec<String> = (1..=200).map(|n| format!("{n}/1")).collect();
        let interval_refs: Vec<&str> = intervals.iter().map(String::as_str).collect();
        let entries = vec![fake_v4l2_enumerate(
            "video/x-raw",
            &[(1920, 1080)],
            &interval_refs,
        )];

        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let device =
            DiscoveredDevice::video("Pathological", "/dev/video0").with_caps_entries(entries);
        *engine.device_registry.lock().unwrap() = registry_with(device);

        let result = engine.list_devices(None).await.expect("list-devices ok");
        let caps = result.devices[0].caps.as_ref().expect("caps present");
        let bound = super::MAX_CAPS_PER_DEVICE;
        assert!(
            caps.len() <= bound,
            "caps count {} exceeds the per-device bound {bound}",
            caps.len(),
        );
    }

    #[tokio::test]
    async fn get_capabilities_emits_profiles_fec_and_latency_range() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let caps = engine
            .get_capabilities()
            .await
            .expect("get-capabilities ok");

        assert_eq!(caps.fec_capable, Some(true), "FEC encode is now offered");
        assert_eq!(
            caps.supported_profiles.as_deref(),
            Some(
                [
                    "balanced".to_string(),
                    "low-latency".to_string(),
                    "resilient".to_string(),
                    "classic".to_string(),
                    "low-latency-fec".to_string(),
                ]
                .as_slice()
            ),
            "the five v1 presets are advertised"
        );
        assert_eq!(
            caps.profile_catalog_version.as_deref(),
            Some(cerastream_ipc::constants::PROFILE_CATALOG_VERSION)
        );
        let range = caps.latency_range.expect("latency range present");
        assert_eq!(range.min, cerastream_ipc::constants::LATENCY_MIN_MS);
        assert_eq!(range.max, cerastream_ipc::constants::LATENCY_MAX_MS);
    }

    fn preview_encoder_factory(video: VideoCodec, platform: PlatformProfile) -> String {
        let base = graph::build(
            platform,
            SourceKind::TestPattern,
            EncodeSpec::new(video, AudioCodec::Aac),
            &Overrides::default(),
        )
        .expect("base encode graph");
        let mut tail = build_encode_tail_spec(&base, video).expect("encode tail");
        splice_preview(&mut tail, &PreviewLegSpec::default()).expect("splice preview leg");
        tail.elements
            .iter()
            .find(|e| e.name.as_deref() == Some("preview_enc"))
            .map(|e| e.factory.clone())
            .expect("preview encoder element present")
    }

    #[test]
    fn preview_leg_encode_is_h264_regardless_of_egress_codec() {
        assert_eq!(
            preview_encoder_factory(VideoCodec::H265, PlatformProfile::Rk3588),
            "x264enc",
            "H.265 egress still taps a software x264 preview"
        );
        assert_eq!(
            preview_encoder_factory(VideoCodec::H264, PlatformProfile::Generic),
            "x264enc"
        );

        let base = graph::build(
            PlatformProfile::Rk3588,
            SourceKind::TestPattern,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
        )
        .expect("rk3588 h265 base");
        let mut tail = build_encode_tail_spec(&base, VideoCodec::H265).expect("tail");
        splice_preview(&mut tail, &PreviewLegSpec::default()).expect("splice");
        assert!(
            tail.elements
                .iter()
                .any(|e| e.name.as_deref() == Some("preview_parse") && e.factory == "h264parse"),
            "preview parser is h264parse regardless of egress codec"
        );
    }

    /// A builder that counts invocations and yields the given typed failure (no
    /// real gst object) so the director's transitions are pure-testable. Each
    /// invocation records the applied id it was asked to build for.
    fn counting_builder(
        builds: Arc<std::sync::atomic::AtomicUsize>,
        seen: Arc<parking_lot::Mutex<Vec<String>>>,
        failure: PreviewSourceFailure,
    ) -> IdlePreviewBuilder {
        Box::new(move |id: &str| {
            builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            seen.lock().push(id.to_owned());
            IdleBuildOutcome::Failed(failure)
        })
    }

    #[test]
    fn shared_preview_leg_tracks_desired_active_without_a_leg() {
        let leg = SharedPreviewLeg::default();
        assert!(!leg.desired_active());
        assert!(!leg.has_leg());

        assert_eq!(leg.activate(Some("/dev/video0")), PreviewActivation::Active);
        assert!(leg.desired_active(), "activation intent is remembered");
        assert!(!leg.has_leg(), "activate never conjures a program leg");

        leg.deactivate();
        assert!(!leg.desired_active());
    }

    #[test]
    fn idle_preview_builder_runs_only_while_idle_and_desired() {
        use std::sync::atomic::Ordering;

        let leg = SharedPreviewLeg::default();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        leg.set_idle_builder(counting_builder(
            Arc::clone(&builds),
            Arc::clone(&seen),
            PreviewSourceFailure::PipelineFailed,
        ));

        // Idle + a consumer connects with an applied source → the idle builder runs.
        leg.activate(Some("/dev/video1"));
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "idle-activate builds one idle pipeline"
        );
        assert!(!leg.session_active());
        assert_eq!(seen.lock().as_slice(), ["/dev/video1"]);

        // A stream session starts → session mode; a re-activation must NOT build an
        // idle pipeline (the device belongs to the program graph).
        leg.enter_session().expect("no idle pipeline to suspend");
        assert!(leg.session_active());
        leg.activate(Some("/dev/video1"));
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "no idle pipeline is built while a session holds the device"
        );

        // The session stops with the consumer still connected → idle re-arms.
        leg.leave_session();
        assert!(!leg.session_active());
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "leaving a session re-arms the idle preview for the still-connected consumer"
        );

        // The last consumer leaves → no rebuild on the next cycle until a consumer
        // reconnects.
        leg.deactivate();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "deactivation does not build"
        );
    }

    #[test]
    fn leaving_a_session_without_a_consumer_does_not_build_idle() {
        use std::sync::atomic::Ordering;

        let leg = SharedPreviewLeg::default();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        leg.set_idle_builder(counting_builder(
            Arc::clone(&builds),
            seen,
            PreviewSourceFailure::PipelineFailed,
        ));

        leg.enter_session().expect("nothing to suspend");
        leg.leave_session();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "no consumer wants preview, so leaving a session builds nothing"
        );
    }

    #[test]
    fn director_transition_table_idle_session_suspended() {
        use std::sync::atomic::Ordering;

        let leg = SharedPreviewLeg::default();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        leg.set_idle_builder(counting_builder(
            Arc::clone(&builds),
            Arc::clone(&seen),
            PreviewSourceFailure::PipelineFailed,
        ));

        // IDLE, no consumer: nothing runs.
        assert!(!leg.session_active());
        assert!(!leg.has_idle());
        assert_eq!(builds.load(Ordering::SeqCst), 0);

        // IDLE → consumer connects: the idle builder is invoked for the applied id.
        leg.activate(Some("/dev/video2"));
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(seen.lock().last().map(String::as_str), Some("/dev/video2"));

        // IDLE → SESSION (enter_session): session mode, device leased away.
        leg.enter_session().expect("no idle pipeline to suspend");
        assert!(leg.session_active(), "entered session mode");
        assert!(
            !leg.has_idle(),
            "idle pipeline suspended for the program graph"
        );

        // SESSION → IDLE (leave_session): re-arms idle for the still-connected
        // consumer (a fresh build for the remembered applied source).
        leg.leave_session();
        assert!(!leg.session_active());
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "idle re-armed on session exit"
        );
        assert_eq!(
            seen.lock().last().map(String::as_str),
            Some("/dev/video2"),
            "re-arm reuses the remembered applied source"
        );

        // IDLE → last consumer leaves: torn down, no rebuild.
        leg.deactivate();
        assert!(!leg.has_idle());
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn start_while_preview_active_suspends_before_build() {
        use std::sync::atomic::Ordering;

        // The start-while-preview-active race: a consumer is previewing idle when a
        // stream starts. enter_session MUST take session mode + release the device
        // BEFORE build_session opens it, and a WS-thread activate racing in during
        // the session must NOT build a second pipeline onto the leased device.
        let leg = SharedPreviewLeg::default();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        leg.set_idle_builder(counting_builder(
            Arc::clone(&builds),
            seen,
            PreviewSourceFailure::PipelineFailed,
        ));

        leg.activate(Some("/dev/video0"));
        let builds_before = builds.load(Ordering::SeqCst);

        leg.enter_session().expect("suspend the idle pipeline");
        assert!(leg.session_active());
        assert!(
            !leg.has_idle(),
            "device released before the program graph opens it"
        );

        // A racing WS activate during the session is absorbed as Active (program tap
        // serves), never a second idle build contending for the leased device.
        assert_eq!(leg.activate(Some("/dev/video0")), PreviewActivation::Active);
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_before,
            "no idle build races the program graph for the capture device"
        );
    }

    #[test]
    fn activate_without_applied_source_yields_no_source_applied() {
        let leg = SharedPreviewLeg::default();
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        leg.set_idle_builder(counting_builder(
            Arc::clone(&builds),
            seen,
            PreviewSourceFailure::PipelineFailed,
        ));

        // A consumer connects but CeraUI applied no source → typed failure, no build.
        assert_eq!(
            leg.activate(None),
            PreviewActivation::Failed(PreviewSourceFailure::NoSourceApplied)
        );
        assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            leg.last_failure(),
            Some(PreviewSourceFailure::NoSourceApplied)
        );
    }

    #[test]
    fn applied_source_selection_prefers_applied_over_first_device() {
        let devices = vec![
            DiscoveredDevice::video("First Cam", "/dev/video0"),
            DiscoveredDevice::video("Applied Cam", "/dev/video2"),
        ];
        // The applied id selects its device, NEVER the first discovered one.
        let picked = select_idle_device(&devices, "/dev/video2").expect("applied device found");
        assert_eq!(picked.id, "/dev/video2");
        assert_ne!(
            picked.id, devices[0].id,
            "never falls back to the first device"
        );
        // An unknown id is a typed source-unavailable failure, not a silent fallback.
        assert_eq!(
            select_idle_device(&devices, "/dev/nope"),
            Err(PreviewSourceFailure::SourceUnavailable)
        );
    }

    #[tokio::test]
    async fn get_capabilities_reports_set_preview_availability() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        assert!(
            engine
                .get_capabilities()
                .await
                .expect("caps")
                .preview
                .is_none(),
            "an unbound preview reports no block (legacy-tolerant)"
        );

        engine.set_preview_availability(PreviewAvailability {
            enabled: true,
            port: Some(9997),
            bound: true,
        });
        let preview = engine
            .get_capabilities()
            .await
            .expect("caps")
            .preview
            .expect("preview availability reported");
        assert!(preview.enabled && preview.bound);
        assert_eq!(preview.port, Some(9997));
    }

    #[test]
    fn audio_delay_sets_ts_offset_and_clamps_on_a_delay() {
        use gstreamer::prelude::*;
        gstreamer::init().expect("gst init");
        let pipeline = gstreamer::Pipeline::new();
        let a_delay = gstreamer::ElementFactory::make("identity")
            .name(super::AUDIO_DELAY_ELEMENT)
            .build()
            .expect("identity");
        pipeline.add(&a_delay).expect("add a_delay");

        super::set_audio_delay(&pipeline, 120);
        assert_eq!(a_delay.property::<i64>("ts-offset"), 120 * 1_000_000);

        let max = cerastream_ipc::constants::AUDIO_DELAY_MAX_MS;
        let clamped = super::clamp_audio_delay_ms(max + 5_000);
        assert_eq!(clamped, max);
        super::set_audio_delay(&pipeline, clamped);
        assert_eq!(
            a_delay.property::<i64>("ts-offset"),
            i64::from(max) * 1_000_000
        );
    }

    #[test]
    fn audio_delay_is_a_noop_without_a_delay_element() {
        gstreamer::init().expect("gst init");
        let pipeline = gstreamer::Pipeline::new();
        super::set_audio_delay(&pipeline, 120);
    }

    #[tokio::test]
    async fn reload_config_clamps_audio_delay_in_applied() {
        use cerastream_ipc::messages::{ReloadAudioConfig, ReloadConfigParams};
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let res = engine
            .reload_config(ReloadConfigParams {
                bitrate: None,
                srt: None,
                audio: Some(ReloadAudioConfig {
                    delay_ms: Some(999_999),
                    delay_ms_signed: None,
                }),
            })
            .await
            .expect("reload-config ok");
        assert_eq!(
            res.applied.audio.expect("audio echoed").delay_ms,
            Some(cerastream_ipc::constants::AUDIO_DELAY_MAX_MS)
        );
    }

    #[tokio::test]
    async fn reload_config_preserves_in_range_audio_delay() {
        use cerastream_ipc::messages::{ReloadAudioConfig, ReloadConfigParams};
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let res = engine
            .reload_config(ReloadConfigParams {
                bitrate: None,
                srt: None,
                audio: Some(ReloadAudioConfig {
                    delay_ms: Some(120),
                    delay_ms_signed: None,
                }),
            })
            .await
            .expect("reload-config ok");
        assert_eq!(res.applied.audio.expect("audio echoed").delay_ms, Some(120));
    }

    #[test]
    fn relay_protocol_default_preserves_direct_srt() {
        use cerastream_core::config::RelayProtocol;
        assert_eq!(Config::default().srt.relay_protocol, RelayProtocol::Srt);
    }

    #[test]
    fn relay_protocol_maps_onto_the_transport_seam() {
        use cerastream_core::config::RelayProtocol;
        use cerastream_transport::RelayProtocol as TransportProtocol;
        assert_eq!(
            super::map_protocol(RelayProtocol::Srtla),
            TransportProtocol::Srtla
        );
        assert_eq!(
            super::map_protocol(RelayProtocol::Srt),
            TransportProtocol::Srt
        );
        assert_eq!(
            super::map_protocol(RelayProtocol::Rist),
            TransportProtocol::Rist
        );
    }

    #[test]
    fn program_audio_device_branch_muxes_device_and_silence_legs() {
        use std::str::FromStr;

        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP program_audio_device_branch: gstreamer init failed");
            return;
        }
        for f in [
            "mpegtsmux",
            "fallbackswitch",
            "alsasrc",
            "audiotestsrc",
            "audioconvert",
            "audioresample",
            "capsfilter",
            "opusenc",
            "opusparse",
            "identity",
            "queue",
        ] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP program_audio_device_branch: '{f}' unavailable");
                return;
            }
        }

        let pipeline = gstreamer::Pipeline::new();
        let mux = gstreamer::ElementFactory::make("mpegtsmux")
            .name("mux")
            .build()
            .expect("mpegtsmux");
        pipeline.add(&mux).expect("add mux");
        let enc = super::NetworkAudioBranch {
            encoder: "opusenc",
            parser: "opusparse",
        };

        let mut branch =
            super::attach_device_audio(&pipeline, &mux, "usbaudio", "default", &enc, -120)
                .expect("device branch builds and links into the program mux");

        // Two switch legs (device + silence) both reach the mux; the a_delay
        // identity carries the initial signed delay for the reload path.
        assert_eq!(branch.active_id(), "usbaudio");
        let a_delay = pipeline
            .by_name(super::AUDIO_DELAY_ELEMENT)
            .expect("a_delay identity present on the program pipeline");
        assert_eq!(a_delay.property::<i64>("ts-offset"), -120 * 1_000_000);

        // switch-audio drives device⇄silence by id; an unknown id is typed.
        assert_eq!(branch.set_active_by_id("silence").unwrap(), "silence");
        assert_eq!(branch.active_id(), "silence");
        assert_eq!(branch.set_active_by_id("usbaudio").unwrap(), "usbaudio");
        assert!(matches!(
            branch.set_active_by_id("ghost"),
            Err(EngineError::AudioDeviceNotFound(_))
        ));

        let _ = gstreamer::Caps::from_str(super::DEFAULT_AUDIO_CAPS).expect("caps parse");
        let _ = pipeline.set_state(gstreamer::State::Null);
    }

    #[test]
    fn silence_only_audio_muxes_a_single_leg() {
        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP silence_only_audio: gstreamer init failed");
            return;
        }
        for f in [
            "mpegtsmux",
            "audiotestsrc",
            "audioconvert",
            "audioresample",
            "capsfilter",
            "opusenc",
            "opusparse",
            "identity",
            "queue",
        ] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP silence_only_audio: '{f}' unavailable");
                return;
            }
        }
        let pipeline = gstreamer::Pipeline::new();
        let mux = gstreamer::ElementFactory::make("mpegtsmux")
            .name("mux")
            .build()
            .expect("mpegtsmux");
        pipeline.add(&mux).expect("add mux");
        let enc = super::NetworkAudioBranch {
            encoder: "opusenc",
            parser: "opusparse",
        };
        super::attach_silence_audio(&pipeline, &mux, &enc, 0)
            .expect("silence-only audio builds and links into the mux");
        assert!(
            pipeline.by_name(super::AUDIO_DELAY_ELEMENT).is_some(),
            "silence branch also carries the a_delay identity"
        );
        let _ = pipeline.set_state(gstreamer::State::Null);
    }

    #[test]
    fn embedded_audio_pad_links_into_mpegtsmux_request_pad() {
        use std::str::FromStr;

        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP embedded_audio_pad_links_into_mpegtsmux: gstreamer init failed");
            return;
        }
        for f in [
            "mpegtsmux",
            "audiotestsrc",
            "capsfilter",
            "audioconvert",
            "audioresample",
            "opusenc",
            "opusparse",
        ] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP embedded_audio_pad_links_into_mpegtsmux: '{f}' unavailable");
                return;
            }
        }

        let pipeline = gstreamer::Pipeline::new();
        let mux = gstreamer::ElementFactory::make("mpegtsmux")
            .build()
            .expect("mpegtsmux");
        pipeline.add(&mux).expect("add mux");

        let src = gstreamer::ElementFactory::make("audiotestsrc")
            .build()
            .expect("audiotestsrc");
        let caps_el = gstreamer::ElementFactory::make("capsfilter")
            .build()
            .expect("capsfilter");
        let caps = gstreamer::Caps::from_str(super::DEFAULT_AUDIO_CAPS).expect("audio caps");
        caps_el.set_property("caps", &caps);
        pipeline.add(&src).expect("add audiotestsrc");
        pipeline.add(&caps_el).expect("add capsfilter");
        src.link(&caps_el).expect("link audiotestsrc -> capsfilter");
        let audio_pad = caps_el.static_pad("src").expect("capsfilter src pad");

        let before = mux.sink_pads().len();
        let branch = super::NetworkAudioBranch {
            encoder: "opusenc",
            parser: "opusparse",
        };
        let mux_sink = super::attach_embedded_audio(&pipeline, &mux, &branch, &audio_pad)
            .expect("embedded audio splices into the mux");

        assert_eq!(
            mux.sink_pads().len(),
            before + 1,
            "the program mux gained exactly one audio request sink pad"
        );
        assert!(
            mux.sink_pads().iter().any(|p| p.name() == mux_sink.name()),
            "the returned pad is the muxer's new audio sink pad"
        );
        assert!(
            audio_pad.is_linked(),
            "the source audio pad linked into the encode branch"
        );

        let _ = pipeline.set_state(gstreamer::State::Null);
    }

    #[test]
    fn network_video_branch_requests_a_switch_sink_pad() {
        use std::str::FromStr;

        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP network_video_branch: gstreamer init failed");
            return;
        }
        for f in [
            "fallbackswitch",
            "videoconvert",
            "videoscale",
            "videorate",
            "capsfilter",
            "queue",
        ] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP network_video_branch: '{f}' unavailable");
                return;
            }
        }

        let pipeline = gstreamer::Pipeline::new();
        let switch = gstreamer::ElementFactory::make("fallbackswitch")
            .build()
            .expect("fallbackswitch");
        pipeline.add(&switch).expect("add switch");
        let caps = gstreamer::Caps::from_str(OUTPUT_CAPS).expect("output caps");

        let before = switch.sink_pads().len();
        let (head, switch_pad) = super::build_network_video_branch(&pipeline, &switch, &caps, 0)
            .expect("network video branch splices into the switch");

        assert_eq!(
            switch.sink_pads().len(),
            before + 1,
            "the switch gained exactly one network video sink pad"
        );
        assert!(
            switch
                .sink_pads()
                .iter()
                .any(|p| p.name() == switch_pad.name()),
            "the returned pad is the switch's new sink pad"
        );
        assert_eq!(
            head.direction(),
            gstreamer::PadDirection::Sink,
            "the branch head sink pad awaits the demux video pad"
        );

        let _ = pipeline.set_state(gstreamer::State::Null);
    }

    #[test]
    fn program_audio_encoder_follows_the_requested_codec() {
        use cerastream_core::graph::AudioCodec;
        use cerastream_ipc::messages::AudioConfig;

        assert_eq!(super::resolve_audio_codec(Some("opus")), AudioCodec::Opus);
        assert_eq!(super::resolve_audio_codec(Some("AAC")), AudioCodec::Aac);
        assert_eq!(super::resolve_audio_codec(None), AudioCodec::Aac);
        assert_eq!(super::resolve_audio_codec(Some("flac")), AudioCodec::Aac);

        let opus = super::resolve_network_audio_branch(Some(&AudioConfig {
            codec: Some("opus".to_string()),
            ..Default::default()
        }));
        assert_eq!(opus.encoder, "opusenc");
        assert_eq!(opus.parser, "opusparse");

        let unknown = super::resolve_network_audio_branch(Some(&AudioConfig {
            codec: Some("weird-codec".to_string()),
            ..Default::default()
        }));
        assert_eq!(unknown.encoder, "voaacenc");
        assert_eq!(unknown.parser, "aacparse");
    }

    #[test]
    fn audio_delay_signed_sets_ts_offset_and_clamps() {
        use gstreamer::prelude::*;
        gstreamer::init().expect("gst init");
        let pipeline = gstreamer::Pipeline::new();
        let a_delay = gstreamer::ElementFactory::make("identity")
            .name(super::AUDIO_DELAY_ELEMENT)
            .build()
            .expect("identity");
        pipeline.add(&a_delay).expect("add a_delay");

        super::set_audio_delay_signed(&pipeline, -120);
        assert_eq!(a_delay.property::<i64>("ts-offset"), -120 * 1_000_000);

        let max = i32::try_from(cerastream_ipc::constants::AUDIO_DELAY_MAX_MS).unwrap();

        let over = super::clamp_audio_delay_ms_signed(999_999);
        assert_eq!(over, max);
        super::set_audio_delay_signed(&pipeline, over);
        assert_eq!(
            a_delay.property::<i64>("ts-offset"),
            i64::from(max) * 1_000_000
        );

        let under = super::clamp_audio_delay_ms_signed(-999_999);
        assert_eq!(under, -max);
    }

    #[tokio::test]
    async fn panic_while_holding_inner_lock_does_not_poison_the_engine() {
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));

        let poisoner = Arc::clone(&engine);
        let handle = thread::spawn(move || {
            let _guard = poisoner.inner.lock();
            panic!("simulated panic while the inner lock is held");
        });
        assert!(handle.join().is_err(), "the poisoner thread must panic");

        // RED on the pre-fix `std::sync::Mutex`: the panic above would have
        // POISONED `inner`, so this `watchdog_healthy()` would re-panic on its
        // `.lock().expect("engine inner poisoned")` and take down the watchdog
        // gate. `parking_lot::Mutex` released the guard cleanly on unwind, so the
        // engine still answers (GREEN).
        assert!(
            engine.watchdog_healthy(),
            "watchdog must stay healthy after a panic released the inner lock"
        );

        let stopped = engine
            .stop(None)
            .await
            .expect("stop re-locks inner and must succeed after recovery");
        assert_eq!(stopped.state, StreamState::Idle);

        let devices = engine
            .list_devices(None)
            .await
            .expect("list-devices re-locks device_registry and must succeed");
        assert!(devices.devices.is_empty());
    }

    #[test]
    fn floor_bitrate_kbps_never_returns_zero() {
        assert_eq!(super::floor_bitrate_kbps(0, 0), 1);
        assert_eq!(super::floor_bitrate_kbps(0, 300), 300);
        assert_eq!(super::floor_bitrate_kbps(250, 300), 300);
        assert_eq!(super::floor_bitrate_kbps(4000, 300), 4000);
        assert_eq!(super::floor_bitrate_kbps(4000, 0), 4000);
    }

    #[test]
    fn floor_bitrate_kbps_covers_zero_one_min_max() {
        // 0: floored to 1 when no higher minimum applies.
        assert_eq!(super::floor_bitrate_kbps(0, 0), 1);
        // 1: the absolute floor.
        assert_eq!(super::floor_bitrate_kbps(1, 0), 1);
        assert_eq!(super::floor_bitrate_kbps(0, 1), 1);
        // min: a sub-minimum target is raised to the configured minimum.
        assert_eq!(super::floor_bitrate_kbps(1, 500), 500);
        // max: the largest representable target passes through unchanged.
        assert_eq!(super::floor_bitrate_kbps(u32::MAX, 500), u32::MAX);
        assert_eq!(super::floor_bitrate_kbps(u32::MAX, u32::MAX), u32::MAX);
    }

    // C9: the 20 ms loop must never write a 0 bitrate to the encoder, even when the
    // balancer's 100 Kbps rounding drives its output to 0 and the configured floor
    // is 0. Pre-fix this recorded `bitrate=0`; the floor guarantees `>= 1`.
    #[test]
    fn bitrate_loop_never_sets_encoder_below_floor() {
        use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use cerastream_bitrate::{
            AdaptiveConfig, AimdConfig, BalancerKind, BalancerRunner, Config as BitrateConfig,
        };
        use cerastream_transport::{
            Transport, TransportConfig, TransportError, TransportStats, PAYLOAD_FULL,
        };

        struct StubTransport;
        impl Transport for StubTransport {
            fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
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

        // A fixed balancer whose max sits below the 100 Kbps rounding step: its
        // output rounds straight to 0 bps — the exact edge that wedged the encoder.
        let cfg = BitrateConfig {
            min_bitrate: 0,
            max_bitrate: 50,
            balancer: BalancerKind::Fixed,
            srt_latency: 2000,
            adaptive: AdaptiveConfig::default(),
            aimd: AimdConfig::default(),
        };
        let runner = BalancerRunner::new(&cfg, None, 2000, PAYLOAD_FULL as i32).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<u32>::new()));
        let spy = {
            let seen = Arc::clone(&seen);
            move |kbps: u32| seen.lock().unwrap().push(kbps)
        };

        let transport: Arc<dyn Transport> = Arc::new(StubTransport);
        let max_bps = Arc::new(AtomicI32::new(50_000));
        let min_bps = 0;
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                super::bitrate_loop(
                    transport,
                    spy,
                    runner,
                    max_bps,
                    min_bps,
                    None,
                    Instant::now(),
                    stop,
                );
            })
        };

        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        let seen = seen.lock().unwrap();
        assert!(
            !seen.is_empty(),
            "the bitrate loop should have applied at least one bitrate"
        );
        assert!(
            seen.iter().all(|&kbps| kbps >= 1),
            "encoder bitrate was driven below the floor: {seen:?}"
        );
    }

    // C8: an EOS on the pipeline bus must be surfaced as a terminal Status event,
    // not silently swallowed (which would stall the stream with no signal).
    #[tokio::test]
    async fn bus_loop_publishes_terminal_status_on_eos() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        use cerastream_ipc::events::Event;
        use cerastream_ipc::messages::StreamState;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP bus_loop_publishes_terminal_status_on_eos: gstreamer init failed");
            return;
        }

        let gst_bus = gstreamer::Bus::new();
        gst_bus
            .post(gstreamer::message::Eos::new())
            .expect("post EOS to test bus");

        let event_bus = EventBus::new();
        let mut rx = event_bus.subscribe();

        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let stop = Arc::clone(&stop);
            let event_bus = event_bus.clone();
            std::thread::spawn(move || {
                super::bus_loop(gst_bus, Some(event_bus), stop);
            })
        };

        let envelope = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a terminal event should be published within 2s")
            .expect("event channel open");

        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        match &envelope.params {
            Event::Status {
                state,
                streaming,
                active_input,
                ..
            } => {
                assert_eq!(*state, StreamState::Idle);
                assert!(!*streaming, "EOS must surface as not-streaming");
                assert!(active_input.is_none());
            }
            other => panic!("expected a terminal Status event on EOS, got {other:?}"),
        }
    }

    // ---- Todo 16: passthrough eligibility matrix + guards (layers A/B/C) ----

    fn dual_codec_device() -> DiscoveredDevice {
        let entries: Vec<CapsEntry> = ["video/x-h264", "video/x-h265", "image/jpeg"]
            .iter()
            .map(|m| CapsEntry::new(m).dims(1920, 1080).framerate("30/1"))
            .collect();
        DiscoveredDevice::video("UVC Dual", "/dev/video0")
            .with_caps(CapsSummary::from_entries(&entries))
            .with_caps_entries(entries)
    }

    fn uvc_h264() -> InputKind {
        InputKind::UvcH264 {
            index: None,
            resolution: None,
            framerate: None,
            profile_high: false,
        }
    }

    fn uvc_h265() -> InputKind {
        InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        }
    }

    // (A) Codec-matched source selection against synthetic device caps.
    #[test]
    fn layer_a_matches_capture_codec_to_output_codec() {
        let dev = dual_codec_device();
        let ovr = Overrides::default();
        assert!(
            matches!(
                libuvc_matched_kind(VideoCodec::H265, &dev, &ovr),
                InputKind::UvcH265 { .. }
            ),
            "H.265 output + device offers H.265 ⇒ capture H.265"
        );
        assert!(
            matches!(
                libuvc_matched_kind(VideoCodec::H264, &dev, &ovr),
                InputKind::UvcH264 { .. }
            ),
            "H.264 output + device offers H.264 ⇒ capture H.264"
        );
    }

    #[test]
    fn layer_a_falls_back_to_the_only_offered_codec() {
        let h265_only = {
            let entries = [CapsEntry::new("video/x-h265")
                .dims(1920, 1080)
                .framerate("30/1")];
            DiscoveredDevice::video("UVC 265", "/dev/video0")
                .with_caps(CapsSummary::from_entries(&entries))
        };
        // H.264 requested but device offers only H.265: capture H.265 (cross-codec).
        assert!(matches!(
            libuvc_matched_kind(VideoCodec::H264, &h265_only, &Overrides::default()),
            InputKind::UvcH265 { .. }
        ));
    }

    // (C) Static eligibility gates.
    #[test]
    fn static_eligibility_passes_same_codec_no_overlay_native_caps() {
        let dev = dual_codec_device();
        let ovr = Overrides::default();
        assert_eq!(
            static_passthrough_eligibility(
                Some(&uvc_h264()),
                Some(&dev),
                VideoCodec::H264,
                false,
                &ovr
            ),
            Ok(uvc_h264())
        );
    }

    #[test]
    fn static_eligibility_rejects_overlay_cross_codec_caps_and_non_compressed() {
        let dev = dual_codec_device();
        let ovr = Overrides::default();
        // same-codec + overlay ⇒ OverlayEnabled
        assert_eq!(
            static_passthrough_eligibility(
                Some(&uvc_h264()),
                Some(&dev),
                VideoCodec::H264,
                true,
                &ovr
            ),
            Err(PassthroughIneligible::OverlayEnabled)
        );
        // cross-codec (H.264 capture, H.265 output) ⇒ CrossCodec
        assert_eq!(
            static_passthrough_eligibility(
                Some(&uvc_h264()),
                Some(&dev),
                VideoCodec::H265,
                false,
                &ovr
            ),
            Err(PassthroughIneligible::CrossCodec)
        );
        // forced caps change (device offers no 720p entry) ⇒ CapsChange
        let scaled = Overrides {
            resolution: Some(Resolution::P720),
            ..Default::default()
        };
        assert_eq!(
            static_passthrough_eligibility(
                Some(&uvc_h264()),
                Some(&dev),
                VideoCodec::H264,
                false,
                &scaled
            ),
            Err(PassthroughIneligible::CapsChange)
        );
        // no compressed kind (test/network/raw) ⇒ NotCompressed
        assert_eq!(
            static_passthrough_eligibility(None, None, VideoCodec::H264, false, &ovr),
            Err(PassthroughIneligible::NotCompressed)
        );
    }

    // (C) The full mode × adaptive × static × GOP-probe consequence matrix.
    fn eligible_probe() -> GopProbe {
        GopProbe::Eligible { duration_ms: 1200 }
    }
    fn ineligible_probe() -> GopProbe {
        GopProbe::Ineligible { duration_ms: 900 }
    }
    fn unknown_probe() -> GopProbe {
        GopProbe::Unknown { duration_ms: 50 }
    }

    #[test]
    fn matrix_same_codec_overlay_resolves_to_transcode() {
        // Overlay makes static ineligible; auto ⇒ transcode (no probe run).
        let d = decide_passthrough(
            VideoPassthrough::Auto,
            false,
            Err(PassthroughIneligible::OverlayEnabled),
            || panic!("probe must NOT run when static-ineligible under auto"),
        )
        .unwrap();
        assert!(matches!(d, PassthroughDecision::Transcode { .. }));
    }

    #[test]
    fn matrix_adaptive_active_auto_transcodes_without_probe() {
        let d = decide_passthrough(VideoPassthrough::Auto, true, Ok(uvc_h264()), || {
            panic!("adaptive-active auto must NOT probe")
        })
        .unwrap();
        match d {
            PassthroughDecision::Transcode { log_reason, .. } => {
                assert_eq!(log_reason, "adaptive-active")
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn matrix_adaptive_active_force_passes_through() {
        let d = decide_passthrough(
            VideoPassthrough::Force,
            true,
            Ok(uvc_h264()),
            eligible_probe,
        )
        .unwrap();
        assert!(matches!(d, PassthroughDecision::Passthrough { .. }));
    }

    #[test]
    fn matrix_auto_gop_too_long_and_unknown_transcode() {
        let long = decide_passthrough(
            VideoPassthrough::Auto,
            false,
            Ok(uvc_h264()),
            ineligible_probe,
        )
        .unwrap();
        match long {
            PassthroughDecision::Transcode {
                gop_probe_outcome, ..
            } => assert_eq!(gop_probe_outcome, "ineligible"),
            other => panic!("{other:?}"),
        }
        let unknown =
            decide_passthrough(VideoPassthrough::Auto, false, Ok(uvc_h264()), unknown_probe)
                .unwrap();
        match unknown {
            PassthroughDecision::Transcode {
                gop_probe_outcome, ..
            } => assert_eq!(gop_probe_outcome, "unknown"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn matrix_force_ineligible_is_typed_failure_naming_the_reason() {
        // static overlay
        assert_eq!(
            decide_passthrough(
                VideoPassthrough::Force,
                false,
                Err(PassthroughIneligible::OverlayEnabled),
                eligible_probe
            )
            .unwrap_err()
            .reason(),
            "overlay-enabled"
        );
        // static caps
        assert_eq!(
            decide_passthrough(
                VideoPassthrough::Force,
                false,
                Err(PassthroughIneligible::CapsChange),
                eligible_probe
            )
            .unwrap_err()
            .reason(),
            "caps-change"
        );
        // probe gop-too-long
        assert_eq!(
            decide_passthrough(
                VideoPassthrough::Force,
                false,
                Ok(uvc_h264()),
                ineligible_probe
            )
            .unwrap_err()
            .reason(),
            "gop-too-long"
        );
        // probe gop-unknown
        assert_eq!(
            decide_passthrough(
                VideoPassthrough::Force,
                false,
                Ok(uvc_h264()),
                unknown_probe
            )
            .unwrap_err()
            .reason(),
            "gop-unknown"
        );
    }

    #[test]
    fn matrix_passthrough_off_transcodes_without_probe() {
        let d = decide_passthrough(VideoPassthrough::Off, false, Ok(uvc_h265()), || {
            panic!("off must NOT probe")
        })
        .unwrap();
        match d {
            PassthroughDecision::Transcode {
                gop_probe_outcome,
                gop_probe_ms,
                log_reason,
            } => {
                assert_eq!(gop_probe_outcome, "skipped");
                assert_eq!(gop_probe_ms, None);
                assert_eq!(log_reason, "passthrough-off");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn matrix_eligible_probe_enters_passthrough_with_the_matched_kind() {
        let d = decide_passthrough(
            VideoPassthrough::Auto,
            false,
            Ok(uvc_h265()),
            eligible_probe,
        )
        .unwrap();
        match d {
            PassthroughDecision::Passthrough { kind, gop_probe_ms } => {
                assert!(matches!(kind, InputKind::UvcH265 { .. }));
                assert_eq!(gop_probe_ms, 1200);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn classify_gop_thresholds() {
        // ≤2s widest gap between ≥2 keyframes ⇒ eligible.
        assert!(matches!(
            classify_gop(&[0, 1_000_000_000, 2_000_000_000], true, 2500),
            GopProbe::Eligible { .. }
        ));
        // >2s gap ⇒ ineligible.
        assert!(matches!(
            classify_gop(&[0, 3_000_000_000], true, 3100),
            GopProbe::Ineligible { .. }
        ));
        // frames seen but no cadence within the full window ⇒ ineligible (too long).
        assert!(matches!(
            classify_gop(&[], true, GOP_PROBE_MAX.as_millis() as u64),
            GopProbe::Ineligible { .. }
        ));
        // nothing observed ⇒ unknown.
        assert!(matches!(
            classify_gop(&[], false, 40),
            GopProbe::Unknown { .. }
        ));
    }

    // (E) set-bitrate during passthrough returns the typed non-applied result.
    #[tokio::test]
    async fn set_bitrate_during_passthrough_is_typed_no_op() {
        let engine = started_passthrough_engine().await;
        let res = engine
            .set_bitrate(SetBitrateParams { max_bitrate: 4000 })
            .await
            .expect("set-bitrate returns a typed result, not an error");
        assert_eq!(res.applied.max_bitrate, 4000, "applied echoes the request");
        assert_eq!(res.bitrate_control, Some(BitrateControl::SourceFixed));
        assert_eq!(res.reason.as_deref(), Some("passthrough"));
        engine.shutdown().await;
    }

    // (E) a bitrate-bearing reload-config during passthrough returns non-applied.
    #[tokio::test]
    async fn reload_config_bitrate_during_passthrough_is_typed_no_op() {
        let engine = started_passthrough_engine().await;
        let params = ReloadConfigParams {
            bitrate: Some(cerastream_ipc::messages::ReloadBitrate {
                min_bitrate: None,
                max_bitrate: Some(5000),
                balancer: None,
            }),
            srt: None,
            audio: None,
        };
        let res = engine.reload_config(params).await.expect("typed result");
        assert_eq!(res.bitrate_control, Some(BitrateControl::SourceFixed));
        assert_eq!(res.reason.as_deref(), Some("passthrough"));
        engine.shutdown().await;
    }

    // (E) switch-input during passthrough fails with the machine-stable reason.
    #[tokio::test]
    async fn switch_input_during_passthrough_requires_restart() {
        let engine = started_passthrough_engine().await;
        let err = engine
            .switch_input(SwitchInputParams {
                input_id: "anything".to_string(),
                mode: InputMode::Manual,
            })
            .await
            .expect_err("switch-input must fail during passthrough");
        match err {
            EngineError::ParamsInvalid(msg) => {
                assert!(
                    msg.starts_with("passthrough-restart-required:"),
                    "machine-stable reason, got: {msg}"
                );
            }
            other => panic!("expected params.invalid, got {other:?}"),
        }
        engine.shutdown().await;
    }

    // (E) the bus watch is alive in passthrough (error surfaces) with NO bitrate thread.
    #[tokio::test]
    async fn passthrough_bus_watch_alive_without_a_bitrate_thread() {
        if gstreamer::init().is_err() {
            eprintln!("SKIP passthrough_bus_watch_alive: gstreamer init failed");
            return;
        }
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        let event_bus = EventBus::new();
        engine.set_bus(event_bus.clone());
        let mut rx = event_bus.subscribe();

        let transport: Arc<dyn Transport> = Arc::new(StubTransport);
        let mut session = Session::fake_passthrough(transport);
        let gst_bus = session.pipeline.bus().expect("pipeline bus");
        engine.spawn_threads(&mut session, BalancerAlgorithm::Adaptive);

        assert!(
            session.bitrate_thread.is_none(),
            "passthrough starts NO adaptive-bitrate thread"
        );
        assert!(
            session.bus_thread.is_some(),
            "passthrough retains the bus watch"
        );

        gst_bus
            .post(gst::message::Error::new(
                gst::CoreError::Failed,
                "synthetic passthrough bus error",
            ))
            .expect("post error to the passthrough bus");

        let envelope = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the bus watch should surface the error within 2s")
            .expect("event channel open");
        assert!(
            matches!(envelope.params, Event::Error { .. }),
            "passthrough bus watch surfaces pipeline errors while no bitrate thread runs"
        );
        session.teardown();
    }

    struct StubTransport;
    impl Transport for StubTransport {
        fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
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

    /// An engine whose next `start` installs a fake PASSTHROUGH session (no encoder,
    /// no switch), so the passthrough guards can be exercised without hardware.
    fn passthrough_engine() -> Engine {
        let _ = gstreamer::init();
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        engine.set_test_session_factory(Arc::new(|| {
            Ok(Session::fake_passthrough(Arc::new(StubTransport)))
        }));
        engine
    }

    /// `passthrough_engine` + a completed `start`, so `inner.session` holds the live
    /// passthrough session the guard tests act on.
    async fn started_passthrough_engine() -> Engine {
        let engine = passthrough_engine();
        engine
            .start(race_start_params())
            .await
            .expect("passthrough fake session starts");
        engine
    }

    fn probes(model: Option<&str>, dmi: Option<&str>) -> HardwareProbes {
        probes_full(None, model, dmi)
    }

    fn probes_full(
        compatible: Option<&str>,
        model: Option<&str>,
        dmi: Option<&str>,
    ) -> HardwareProbes {
        let compatible = compatible.map(str::to_string);
        let model = model.map(str::to_string);
        let dmi = dmi.map(str::to_string);
        HardwareProbes {
            device_tree_compatible: Box::new(move || compatible.clone()),
            device_tree_model: Box::new(move || model.clone()),
            dmi_product_name: Box::new(move || dmi.clone()),
        }
    }

    fn cfg_with_hardware(token: &str) -> Config {
        let mut cfg = Config::default();
        cfg.platform.hardware = Some(token.to_string());
        cfg
    }

    #[test]
    fn config_hardware_key_wins_without_probing_hardware() {
        let panicking = HardwareProbes {
            device_tree_compatible: Box::new(|| {
                panic!("config key must win without probing hardware")
            }),
            device_tree_model: Box::new(|| panic!("config key must win without probing hardware")),
            dmi_product_name: Box::new(|| panic!("config key must win without probing hardware")),
        };
        assert_eq!(
            resolve_hardware_kind(&cfg_with_hardware("rk3588"), &panicking),
            HardwareKind::Rk3588
        );
    }

    #[test]
    fn config_rk3588_builds_engine_with_rk_encoder_profile() {
        let platform = resolve_hardware_kind(&cfg_with_hardware("rk3588"), &probes(None, None));
        let engine = Engine::new(Config::default(), platform);
        assert_eq!(engine.platform, HardwareKind::Rk3588);
        let profile = cerastream_hal::profile(engine.platform);
        assert!(profile.capabilities().hardware_accelerated);
        assert_eq!(profile.h265_encoder().element, "mpph265enc");
    }

    #[test]
    fn autodetect_rockchip_device_tree_resolves_rk3588() {
        let resolved = resolve_hardware_kind(
            &Config::default(),
            &probes(Some("Rockchip RK3588 EVB"), None),
        );
        assert_eq!(resolved, HardwareKind::Rk3588);
    }

    #[test]
    fn autodetect_rk3588_from_compatible_when_model_omits_soc() {
        let resolved = resolve_hardware_kind(
            &Config::default(),
            &probes_full(
                Some("radxa,rock-5b-plus\0rockchip,rk3588\0"),
                Some("Radxa ROCK 5B+"),
                None,
            ),
        );
        assert_eq!(resolved, HardwareKind::Rk3588);
    }

    #[test]
    fn autodetect_jetson_device_tree_resolves_jetson() {
        let p = probes(Some("NVIDIA Jetson Orin Nano Developer Kit"), None);
        assert_eq!(detect_hardware_kind(&p), HardwareKind::Jetson);
    }

    #[test]
    fn autodetect_n100_dmi_resolves_n100() {
        let p = probes(Some("Default string"), Some("Intel N100 Mini PC"));
        assert_eq!(detect_hardware_kind(&p), HardwareKind::N100);
    }

    #[test]
    fn autodetect_unknown_host_resolves_generic() {
        let p = probes(Some("Acme Board v2"), Some("Acme Desktop"));
        assert_eq!(
            resolve_hardware_kind(&Config::default(), &p),
            HardwareKind::Generic
        );
    }

    #[test]
    fn autodetect_unreadable_probes_resolve_generic() {
        assert_eq!(
            detect_hardware_kind(&probes(None, None)),
            HardwareKind::Generic
        );
    }

    #[test]
    fn config_generic_key_overrides_device_tree_markers() {
        let p = probes(Some("Rockchip RK3588 EVB"), None);
        assert_eq!(
            resolve_hardware_kind(&cfg_with_hardware("generic"), &p),
            HardwareKind::Generic
        );
    }

    #[test]
    fn config_hardware_tokens_lockstep_with_hal_parser() {
        for token in cerastream_core::config::PLATFORM_HARDWARE_TOKENS {
            assert!(
                HardwareKind::from_identity(token).is_ok(),
                "hal must accept config token {token:?}"
            );
        }
    }

    #[test]
    fn hardware_override_warning_names_both_override_and_detected() {
        let detects_rk3588 = probes_full(Some("rockchip,rk3588"), None, None);
        let warning = hardware_override_warning(&cfg_with_hardware("generic"), &detects_rk3588)
            .expect("an active override must produce a warning");
        assert!(
            warning.contains("generic") && warning.contains("rk3588"),
            "the warning names BOTH the override ('generic') and the detected ('rk3588') value: {warning}"
        );
    }

    #[test]
    fn hardware_override_warning_absent_without_override() {
        let detects_rk3588 = probes_full(Some("rockchip,rk3588"), None, None);
        assert!(
            hardware_override_warning(&Config::default(), &detects_rk3588).is_none(),
            "no override configured ⇒ detection is authoritative ⇒ no warning"
        );
    }

    mod reconnect {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
        use cerastream_transport::reconnect::{
            Clock, ReconnectController, ReconnectOutcome, RECONNECT_DEFAULT_MAX_ATTEMPTS,
        };
        use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

        use crate::engine::ReconnectArm;

        struct NoSleepClock;
        impl Clock for NoSleepClock {
            fn sleep(&self, _dur: Duration) {}
        }

        struct SpyTransport {
            start_calls: AtomicUsize,
            stop_calls: AtomicUsize,
            fail_starts: usize,
            reason: i32,
        }

        impl SpyTransport {
            fn new(fail_starts: usize, reason: i32) -> Self {
                Self {
                    start_calls: AtomicUsize::new(0),
                    stop_calls: AtomicUsize::new(0),
                    fail_starts,
                    reason,
                }
            }
            fn starts(&self) -> usize {
                self.start_calls.load(Ordering::SeqCst)
            }
            fn stops(&self) -> usize {
                self.stop_calls.load(Ordering::SeqCst)
            }
        }

        impl Transport for SpyTransport {
            fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
                let n = self.start_calls.fetch_add(1, Ordering::SeqCst);
                if n < self.fail_starts {
                    Err(TransportError::Connect(self.reason))
                } else {
                    Ok(())
                }
            }

            fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
                Ok(payload.len())
            }

            fn stats(&self) -> Result<TransportStats, TransportError> {
                Ok(TransportStats::default())
            }

            fn stop(&self) {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[test]
        fn transient_failure_reconnects_and_resumes() {
            // Given a transport that fails one connect then recovers, while frame
            // liveness has already stalled past the watchdog threshold.
            let spy = Arc::new(SpyTransport::new(1, -1));
            let transport: Arc<dyn Transport> = Arc::clone(&spy) as Arc<dyn Transport>;
            let cfg = TransportConfig::loopback(9000);
            let mut controller = ReconnectController::with_defaults();
            let liveness = FrameLiveness::new(DEFAULT_STALL_MS, 0);
            let now_ms = DEFAULT_STALL_MS + 10_000;
            assert!(!liveness.advancing_at(now_ms), "precondition: stalled");

            // When the engine drives an in-process reconnect episode.
            let outcome = ReconnectArm {
                transport: &transport,
                cfg: &cfg,
                controller: &mut controller,
                liveness: &liveness,
            }
            .drive(&NoSleepClock, now_ms);

            // Then the same transport is stopped+started until it reconnects, and
            // liveness re-arms so the watchdog ping resumes (no systemd restart).
            assert_eq!(outcome, ReconnectOutcome::Reconnected { attempts: 2 });
            assert_eq!(spy.starts(), 2, "start retried once then succeeded");
            assert_eq!(spy.stops(), 2, "stop called once per attempt before start");
            assert!(liveness.advancing_at(now_ms), "frame liveness re-armed");
            assert_eq!(liveness.last_frame_ms(), now_ms);
        }

        #[test]
        fn persistent_failure_escalates_after_bounded_window() {
            // Given a transport whose connect never recovers.
            let spy = Arc::new(SpyTransport::new(usize::MAX, -1));
            let transport: Arc<dyn Transport> = Arc::clone(&spy) as Arc<dyn Transport>;
            let cfg = TransportConfig::loopback(9000);
            let mut controller = ReconnectController::with_defaults();
            let liveness = FrameLiveness::new(DEFAULT_STALL_MS, 0);
            let now_ms = DEFAULT_STALL_MS + 10_000;

            // When the engine drives the reconnect episode to completion.
            let outcome = ReconnectArm {
                transport: &transport,
                cfg: &cfg,
                controller: &mut controller,
                liveness: &liveness,
            }
            .drive(&NoSleepClock, now_ms);

            // Then it stops after exactly the bounded window (never an infinite
            // loop) and leaves liveness stalled for the watchdog/systemd backstop.
            let attempts = RECONNECT_DEFAULT_MAX_ATTEMPTS;
            assert_eq!(outcome, ReconnectOutcome::Exhausted { attempts });
            assert_eq!(
                spy.starts() as i32,
                attempts,
                "bounded attempts, not infinite"
            );
            assert!(!liveness.advancing_at(now_ms), "liveness stays stalled");
            assert_eq!(
                liveness.count(),
                0,
                "no frame recorded on a failed reconnect"
            );
        }
    }

    fn spool_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cerastream-engine-spool-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn spool_flag_off_yields_no_spool_so_egress_is_unchanged() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let spool = engine.build_spool().expect("build_spool ok");
        assert!(
            spool.is_none(),
            "default config has spool OFF — the appsink→transport path stays byte-identical"
        );
    }

    #[test]
    fn spool_flag_on_builds_disk_ring_online_and_empty() {
        let dir = spool_temp_dir("on");
        let mut cfg = Config::default();
        cfg.spool.enabled = true;
        cfg.spool.dir = dir.to_string_lossy().into_owned();
        let engine = Engine::new(cfg, HardwareKind::Generic);

        let spool = engine
            .build_spool()
            .expect("build_spool ok")
            .expect("spool present when enabled");
        assert!(!spool.is_engaged(), "ring starts online (bypassed)");
        assert!(spool.is_empty(), "ring is empty while online");
        assert!(
            dir.is_dir(),
            "segment dir created under the configured /data path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod discontinuity_tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use parking_lot::Mutex;

    use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

    use super::{
        mark_chunk_discontinuous, set_discontinuity_indicator, DiscontinuityError,
        TS_DISCONTINUITY_BIT, TS_PACKET_LEN,
    };
    use crate::spool::{DiskSpool, DrainStep, FreeSpaceProbe, SpoolBudget};

    /// Replay a spool to a transport exactly as `Engine::drain_tick` does (mark
    /// the first packet, FIFO-send the rest), but unbounded — the test helper.
    fn replay_all(spool: &DiskSpool, transport: &dyn Transport) {
        let mut first = true;
        while let DrainStep::Chunk(mut chunk) = spool.drain_next().expect("drain read") {
            if first {
                mark_chunk_discontinuous(&mut chunk);
                first = false;
            }
            if transport.send(&chunk).is_err() {
                break;
            }
        }
    }

    struct RecordingTransport {
        sent: Mutex<Vec<Vec<u8>>>,
    }

    impl Transport for RecordingTransport {
        fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
            Ok(())
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            self.sent.lock().push(payload.to_vec());
            Ok(payload.len())
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            Err(TransportError::NotConnected)
        }
        fn stop(&self) {}
    }

    fn ts_packet_payload_only(cc: u8, fill: u8) -> [u8; TS_PACKET_LEN] {
        let mut p = [fill; TS_PACKET_LEN];
        p[0] = 0x47;
        p[1] = 0x00;
        p[2] = 0x21;
        p[3] = 0x10 | (cc & 0x0f);
        p
    }

    fn ts_packet_with_adaptation(cc: u8, fill: u8) -> [u8; TS_PACKET_LEN] {
        let mut p = [fill; TS_PACKET_LEN];
        p[0] = 0x47;
        p[1] = 0x00;
        p[2] = 0x21;
        p[3] = 0x30 | (cc & 0x0f);
        p[4] = 1;
        p[5] = 0x00;
        p
    }

    #[test]
    fn sets_bit_in_existing_adaptation_field() {
        let mut p = ts_packet_with_adaptation(3, 0xab);
        set_discontinuity_indicator(&mut p).unwrap();
        assert_eq!(p[3] & 0x30, 0x30, "AFC stays adaptation+payload");
        assert_eq!(p[4], 1, "adaptation_field_length unchanged");
        assert_eq!(
            p[5], TS_DISCONTINUITY_BIT,
            "only the discontinuity bit is set"
        );
    }

    #[test]
    fn adds_adaptation_field_when_payload_only() {
        let mut p = ts_packet_payload_only(5, 0xcd);
        let original_payload = p[4..TS_PACKET_LEN].to_vec();
        set_discontinuity_indicator(&mut p).unwrap();
        assert_eq!(p[3] & 0x30, 0x30, "AFC promoted to adaptation+payload");
        assert_eq!(p[4], 1, "new adaptation_field_length = 1");
        assert_eq!(
            p[5], TS_DISCONTINUITY_BIT,
            "new flags byte: only discontinuity set"
        );
        assert_eq!(
            &p[6..TS_PACKET_LEN],
            &original_payload[..TS_PACKET_LEN - 6],
            "payload shifted right two bytes, head preserved"
        );
    }

    #[test]
    fn rejects_non_sync_byte() {
        let mut p = ts_packet_payload_only(0, 0);
        p[0] = 0x00;
        assert_eq!(
            set_discontinuity_indicator(&mut p),
            Err(DiscontinuityError::NotSyncByte)
        );
    }

    #[test]
    fn rejects_reserved_adaptation_control() {
        let mut p = ts_packet_payload_only(0, 0);
        p[3] &= !0x30;
        assert_eq!(
            set_discontinuity_indicator(&mut p),
            Err(DiscontinuityError::ReservedAdaptationControl)
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cerastream-disc-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn engaged_spool(dir: PathBuf) -> DiskSpool {
        let probe: FreeSpaceProbe = Arc::new(|_: &Path| Ok(1 << 30));
        let sp = DiskSpool::with_free_space_probe(
            dir,
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 0,
            },
            probe,
        )
        .expect("open spool");
        sp.set_engaged(true);
        sp
    }

    #[test]
    fn drain_marks_only_the_first_packet() {
        let dir = temp_dir("drain");
        let spool = engaged_spool(dir.clone());
        let chunk0 = ts_packet_payload_only(0, 0x11);
        let chunk1 = ts_packet_payload_only(1, 0x22);
        spool.write_chunk(&chunk0).unwrap();
        spool.write_chunk(&chunk1).unwrap();

        let transport = RecordingTransport {
            sent: Mutex::new(Vec::new()),
        };
        replay_all(&spool, &transport);

        assert!(!spool.is_engaged(), "drain caught up and returned to live");
        let sent = transport.sent.lock();
        assert_eq!(sent.len(), 2, "both chunks replayed in FIFO order");
        assert_eq!(
            sent[0][3] & 0x30,
            0x30,
            "first packet gained an adaptation field"
        );
        assert_eq!(
            sent[0][5] & TS_DISCONTINUITY_BIT,
            TS_DISCONTINUITY_BIT,
            "first drained packet is marked discontinuous"
        );
        assert_eq!(
            sent[1],
            chunk1.to_vec(),
            "subsequent drained packet replays byte-for-byte unchanged"
        );
        drop(sent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_path_leaves_packets_unmarked() {
        let packet = ts_packet_with_adaptation(7, 0x33);
        let transport = RecordingTransport {
            sent: Mutex::new(Vec::new()),
        };
        transport.send(&packet).unwrap();
        let sent = transport.sent.lock();
        assert_eq!(
            sent[0][5] & TS_DISCONTINUITY_BIT,
            0,
            "the steady-state live path never sets discontinuity"
        );
    }
}

/// Task 31 — all-links-down detection + spool/drain coordination. These drive the
/// real production seams (`egress_chunk` producer, `drain_next`/`mark_chunk_
/// discontinuous`, and `Engine::{reconnect_tick,drain_tick}`) end to end.
#[cfg(test)]
mod spool_coordination_tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;

    use cerastream_core::config::Config;
    use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
    use cerastream_hal::HardwareKind;
    use cerastream_ipc::messages::StreamState;
    use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

    use super::{
        egress_chunk, mark_chunk_discontinuous, streaming_status, Engine, NetworkCodecCell, Session,
    };
    use crate::spool::{DiskSpool, DrainStep, FreeSpaceProbe, SpoolBudget, SEGMENT_BYTES};

    const TS_PACKET_LEN: usize = 188;
    const TS_DISCONTINUITY_BIT: u8 = 0x80;

    /// A transport whose link can be toggled up/down mid-test: while down, `send`
    /// and `start` fail (every link is down); while up, `send` records the payload
    /// and `start` succeeds (the reconnect lands).
    struct LinkTransport {
        up: AtomicBool,
        sent: Mutex<Vec<Vec<u8>>>,
        starts: AtomicUsize,
        stops: AtomicUsize,
    }

    impl LinkTransport {
        fn new(up: bool) -> Self {
            Self {
                up: AtomicBool::new(up),
                sent: Mutex::new(Vec::new()),
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
            }
        }
        fn set_up(&self, up: bool) {
            self.up.store(up, Ordering::Release);
        }
        fn sent(&self) -> Vec<Vec<u8>> {
            self.sent.lock().clone()
        }
    }

    impl Transport for LinkTransport {
        fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if self.up.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(TransportError::Connect(-1))
            }
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            if self.up.load(Ordering::Acquire) {
                self.sent.lock().push(payload.to_vec());
                Ok(payload.len())
            } else {
                Err(TransportError::Send(-1))
            }
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            Err(TransportError::NotConnected)
        }
        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cerastream-task31-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn fixed_free(bytes: u64) -> FreeSpaceProbe {
        Arc::new(move |_: &Path| Ok(bytes))
    }

    fn settable_free(bytes: u64) -> (FreeSpaceProbe, Arc<AtomicU64>) {
        let cell = Arc::new(AtomicU64::new(bytes));
        let probe_cell = Arc::clone(&cell);
        let probe: FreeSpaceProbe =
            Arc::new(move |_: &Path| Ok(probe_cell.load(Ordering::Relaxed)));
        (probe, cell)
    }

    fn open_spool(dir: PathBuf, max_bytes: u64, reserve: u64, free: u64) -> DiskSpool {
        DiskSpool::with_free_space_probe(
            dir,
            SpoolBudget {
                max_bytes,
                data_reserve_bytes: reserve,
            },
            fixed_free(free),
        )
        .expect("open spool")
    }

    /// One MPEG-TS chunk of 7 packets (mpegtsmux `alignment=7`, 1316 bytes), each
    /// packet a valid sync-byte, payload-only packet so the discontinuity rewrite
    /// has a real first packet to edit.
    fn ts_chunk(seed: u8) -> Vec<u8> {
        let mut chunk = vec![seed; TS_PACKET_LEN * 7];
        for i in 0..7u8 {
            let base = usize::from(i) * TS_PACKET_LEN;
            chunk[base] = 0x47;
            chunk[base + 1] = 0x00;
            chunk[base + 2] = 0x21;
            chunk[base + 3] = 0x10 | (seed.wrapping_add(i) & 0x0f);
        }
        chunk
    }

    /// Replay a spool to a transport exactly as `Engine::drain_tick` does — mark
    /// the first packet discontinuous, FIFO-send the rest — but unbounded.
    fn drain_to(spool: &DiskSpool, transport: &dyn Transport) {
        let mut first = true;
        while let DrainStep::Chunk(mut chunk) = spool.drain_next().expect("drain read") {
            if first {
                mark_chunk_discontinuous(&mut chunk);
                first = false;
            }
            if transport.send(&chunk).is_err() {
                break;
            }
        }
    }

    // Scenario 1: uplink loss → ring grows → reconnect → FIFO drain → live resume,
    // bytes bounded, no watchdog false-kill (the appsink keeps returning Ok).
    #[test]
    fn uplink_loss_buffers_then_drains_fifo_and_resumes_live() {
        let dir = temp_dir("uplink-loss");
        let spool = open_spool(dir.clone(), 1 << 20, 0, 1 << 30);
        let transport = LinkTransport::new(false);
        let rr = AtomicBool::new(false);

        let chunks: Vec<Vec<u8>> = (0..50u8).map(ts_chunk).collect();
        for c in &chunks {
            assert!(
                egress_chunk(c, &transport, Some(&spool), &rr),
                "the pipeline stays alive (Ok) while every link is down"
            );
        }
        assert!(
            spool.is_engaged(),
            "the first send failure engaged the ring (all-links-down detection)"
        );
        assert!(rr.load(Ordering::Acquire), "a reconnect was requested");
        assert!(transport.sent().is_empty(), "nothing egressed while down");
        let buffered = spool.spooled_bytes();
        assert!(
            buffered > 0 && buffered <= (1 << 20) + SEGMENT_BYTES,
            "the ring grew but stayed within the effective budget: {buffered}"
        );

        transport.set_up(true);
        drain_to(&spool, &transport);

        assert!(!spool.is_engaged(), "the ring caught up → back to live");
        let sent = transport.sent();
        assert_eq!(
            sent.len(),
            50,
            "every buffered chunk replayed in FIFO order"
        );
        assert_eq!(
            sent[0][3] & 0x30,
            0x30,
            "first replayed packet gained adaptation"
        );
        assert_eq!(
            sent[0][5] & TS_DISCONTINUITY_BIT,
            TS_DISCONTINUITY_BIT,
            "only the first replayed packet is marked discontinuous"
        );
        for (i, (got, want)) in sent.iter().zip(chunks.iter()).enumerate().skip(1) {
            assert_eq!(got, want, "chunk {i} replayed byte-for-byte, in order");
        }

        assert!(
            egress_chunk(&chunks[0], &transport, Some(&spool), &rr),
            "post-drain egress is live again"
        );
        assert_eq!(
            transport.sent().len(),
            51,
            "the new chunk went straight to the transport"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Scenario 2: full spool — far more than the budget → oldest dropped, the
    // producer returns immediately (never blocks), total bytes stay within budget.
    #[test]
    fn full_spool_drops_oldest_and_producer_never_blocks() {
        let dir = temp_dir("full-spool");
        let budget = 20_000u64;
        let spool = open_spool(dir.clone(), budget, 0, 1 << 30);
        let transport = LinkTransport::new(false);
        let rr = AtomicBool::new(false);

        let n = 200u32;
        let start = Instant::now();
        for i in 0..n {
            let chunk = vec![(i & 0xff) as u8; 1024];
            assert!(
                egress_chunk(&chunk, &transport, Some(&spool), &rr),
                "the producer returns immediately under overflow (never blocks)"
            );
        }
        let per = start.elapsed() / n;
        assert!(
            per < Duration::from_millis(50),
            "drop-oldest must never block the producer: {per:?}/chunk"
        );
        assert!(spool.is_engaged());
        let total = spool.spooled_bytes();
        assert!(
            total <= budget + SEGMENT_BYTES,
            "drop-oldest keeps total within the budget: {total} > {budget}"
        );

        transport.set_up(true);
        drain_to(&spool, &transport);
        let got = transport.sent().len();
        assert!(
            got > 0 && got < n as usize,
            "the oldest segments were evicted (got {got}, produced {n})"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Scenario 3: the shipped defaults (1 GiB ring + 512 MiB reserve) against the
    // 2 GiB /data floor provably cannot fill the partition.
    #[test]
    fn default_budget_and_reserve_cannot_fill_data() {
        let cfg = Config::default();
        let max_bytes = cfg.spool.max_bytes;
        let reserve = cfg.spool.data_reserve_bytes;
        assert_eq!(max_bytes, 1_073_741_824, "SPOOL_MAX_BYTES default = 1 GiB");
        assert_eq!(
            reserve, 536_870_912,
            "SPOOL_DATA_RESERVE_BYTES default = 512 MiB"
        );

        let data_floor: u64 = 2048 * 1024 * 1024;
        let dir = temp_dir("cannot-fill");
        let spool = open_spool(dir.clone(), max_bytes, reserve, data_floor);

        assert_eq!(
            spool.effective_budget(),
            max_bytes,
            "min(1 GiB, 2 GiB − 512 MiB) = 1 GiB"
        );
        assert!(
            spool.effective_budget() + reserve <= data_floor,
            "a full 1 GiB ring + 512 MiB reserve fits inside the 2 GiB /data floor"
        );
        assert!(
            data_floor - spool.effective_budget() >= reserve,
            "the reserve floor is always preserved"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Scenario 4: low-space — free(/data) < reserve → incoming dropped (ring does
    // not grow), the producer still never blocks, and the backlog keeps draining.
    #[test]
    fn low_space_drops_incoming_producer_never_blocks_drain_continues() {
        let dir = temp_dir("low-space");
        let (probe, free) = settable_free(1 << 20);
        let spool = DiskSpool::with_free_space_probe(
            dir.clone(),
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 4096,
            },
            probe,
        )
        .expect("open spool");
        let transport = LinkTransport::new(false);
        let rr = AtomicBool::new(false);

        for _ in 0..5 {
            assert!(egress_chunk(&vec![1u8; 256], &transport, Some(&spool), &rr));
        }
        let staged = spool.spooled_bytes();
        assert!(staged > 0);

        free.store(1000, Ordering::Relaxed);
        assert_eq!(spool.effective_budget(), 0, "free < reserve ⇒ budget 0");

        let start = Instant::now();
        for _ in 0..5 {
            assert!(
                egress_chunk(&vec![9u8; 256], &transport, Some(&spool), &rr),
                "the producer never blocks on low-space (drops incoming)"
            );
        }
        assert!(start.elapsed() < Duration::from_millis(50));
        assert_eq!(
            spool.spooled_bytes(),
            staged,
            "low-space drops incoming — the ring does not grow"
        );

        transport.set_up(true);
        drain_to(&spool, &transport);
        assert_eq!(
            transport.sent().len(),
            5,
            "the chunks buffered before low-space still drained"
        );
        assert!(!spool.is_engaged());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Watchdog distinction: while buffering, the appsink keeps returning Ok so a
    // frame-liveness tick is recorded every chunk (watchdog stays alive); only a
    // true frame stall (no egress at all) lets liveness lapse and withholds.
    #[test]
    fn buffering_keeps_watchdog_alive_only_encode_death_withholds() {
        let dir = temp_dir("watchdog");
        let spool = open_spool(dir.clone(), 1 << 20, 0, 1 << 30);
        let transport = LinkTransport::new(false);
        let rr = AtomicBool::new(false);
        let liveness = FrameLiveness::new(DEFAULT_STALL_MS, 0);

        for i in 0..20u64 {
            assert!(
                egress_chunk(&ts_chunk(i as u8), &transport, Some(&spool), &rr),
                "buffering keeps the appsink flowing (Ok)"
            );
            liveness.record((i + 1) * 100);
        }
        assert!(
            liveness.advancing_at(20 * 100 + 10),
            "watchdog stays healthy while merely buffering"
        );
        assert!(
            !liveness.advancing_at(20 * 100 + DEFAULT_STALL_MS + 1),
            "a true encode stall (no frames) does withhold the ping"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Engine wiring: reconnect_tick opens the drain session, drain_tick replays
    // the ring FIFO and disengages, the engine returns to live.
    #[test]
    fn engine_reconnect_then_drain_tick_replays_and_resumes() {
        if gstreamer::init().is_err() {
            eprintln!("SKIP engine_reconnect_then_drain_tick_replays_and_resumes: gst init failed");
            return;
        }
        let dir = temp_dir("engine-wiring");
        let spool = Arc::new(open_spool(dir.clone(), 1 << 20, 0, 1 << 30));
        spool.set_engaged(true);
        let chunks: Vec<Vec<u8>> = (0..10u8).map(ts_chunk).collect();
        for c in &chunks {
            spool.write_chunk(c).expect("buffer chunk");
        }

        let link = Arc::new(LinkTransport::new(true));
        let transport: Arc<dyn Transport> = link.clone();
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let mut session = Session::fake(transport);
        session.spool = Some(Arc::clone(&spool));
        session.reconnect_request.store(true, Ordering::Release);
        {
            let mut inner = engine.inner.lock();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        engine.reconnect_tick();
        assert!(
            engine
                .inner
                .lock()
                .session
                .as_ref()
                .is_some_and(|s| s.draining),
            "a successful reconnect with a buffered ring opens a drain session"
        );

        for _ in 0..100 {
            engine.drain_tick();
            let still = engine
                .inner
                .lock()
                .session
                .as_ref()
                .is_some_and(|s| s.draining);
            if !still {
                break;
            }
        }

        assert!(
            !spool.is_engaged(),
            "drain_tick caught up → spool back to live"
        );
        let sent = link.sent();
        assert_eq!(sent.len(), 10, "the whole ring replayed via drain_tick");
        assert_eq!(
            sent[0][5] & TS_DISCONTINUITY_BIT,
            TS_DISCONTINUITY_BIT,
            "drain_tick marked the first replayed packet discontinuous"
        );
        assert_eq!(
            sent[9], chunks[9],
            "later replayed packets are byte-identical"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Task 32: buffering_tick emits a buffering Status when the ring engages
    // (buffering starts) and a recovery Status when it drains, and rate-limits a
    // steady-state tick (no edge → no event).
    #[tokio::test]
    async fn buffering_tick_publishes_engage_then_recovery_status() {
        use cerastream_ipc::events::Event;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP buffering_tick_publishes_engage_then_recovery_status: gst init failed");
            return;
        }
        let dir = temp_dir("buffering-tick");
        let spool = Arc::new(open_spool(dir.clone(), 1 << 20, 0, 1 << 30));
        spool.set_engaged(true);
        spool.write_chunk(&ts_chunk(0)).expect("buffer one chunk");

        let transport: Arc<dyn Transport> = Arc::new(LinkTransport::new(true));
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        engine.set_bus(bus);

        let mut session = Session::fake(transport);
        session.spool = Some(Arc::clone(&spool));
        {
            let mut inner = engine.inner.lock();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        // Buffering starts: the engaged ring yields buffering=true + spooled bytes.
        engine.buffering_tick();
        let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a buffering status within 2s")
            .expect("event channel open");
        match &env.params {
            Event::Status {
                buffering,
                spooled_bytes,
                streaming,
                ..
            } => {
                assert_eq!(*buffering, Some(true), "engage edge → buffering=true");
                assert!(
                    spooled_bytes.unwrap() > 0,
                    "engage status carries spooled bytes"
                );
                assert!(*streaming);
            }
            other => panic!("expected a buffering Status, got {other:?}"),
        }

        // Steady state (still engaged, no new edge) is rate-limited: no event.
        engine.buffering_tick();
        assert!(
            rx.try_recv().is_err(),
            "steady buffering must not spam the bus"
        );

        // Recovery: the ring drains and disengages → buffering=false.
        while spool.read_chunk().expect("drain ring").is_some() {}
        spool.set_engaged(false);
        engine.buffering_tick();
        let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a recovery status within 2s")
            .expect("event channel open");
        match &env.params {
            Event::Status { buffering, .. } => {
                assert_eq!(*buffering, Some(false), "disengage edge → buffering=false");
            }
            other => panic!("expected a recovery Status, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Todo 10: a session-bearing streaming Status reports the RESOLVED encode
    // (codec/res/fps + transcode decoder) and its active input; the NEXT status
    // frame after a switch-input reports the new active input.
    #[tokio::test]
    async fn streaming_status_reports_resolved_active_encode_and_follows_switch() {
        use cerastream_ipc::events::Event;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP streaming_status_reports_resolved_active_encode: gst init failed");
            return;
        }
        let dir = temp_dir("active-encode-status");
        let spool = Arc::new(open_spool(dir.clone(), 1 << 20, 0, 1 << 30));
        spool.set_engaged(true);
        for i in 0..4u8 {
            spool.write_chunk(&ts_chunk(i)).expect("buffer chunk");
        }

        let transport: Arc<dyn Transport> = Arc::new(LinkTransport::new(true));
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        engine.set_bus(bus);

        let mut session = Session::fake(transport);
        session.spool = Some(Arc::clone(&spool));
        session.reconnect_request.store(true, Ordering::Release);
        session.encode_codec = "h264".to_string();
        session.encode_resolution = "1920x1080".to_string();
        session.encode_framerate = 29.97;
        session.encode_decoder = Some("mppvideodec".to_string());
        session.active = "a".to_string();
        {
            let mut inner = engine.inner.lock();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        engine.reconnect_tick();
        let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a streaming status within 2s")
            .expect("event channel open");
        match &env.params {
            Event::Status {
                streaming,
                active_encode,
                ..
            } => {
                assert!(*streaming);
                let ae = active_encode
                    .as_ref()
                    .expect("a session-bearing status carries active_encode");
                assert_eq!(ae.codec, "h264", "resolved codec, not the request");
                assert_eq!(ae.resolution, "1920x1080");
                assert!((ae.framerate - 29.97).abs() < f64::EPSILON);
                assert_eq!(
                    ae.decoder.as_deref(),
                    Some("mppvideodec"),
                    "a transcoding session reports its decode element"
                );
                assert_eq!(ae.active_input.as_deref(), Some("a"));
            }
            other => panic!("expected a streaming Status, got {other:?}"),
        }

        {
            let mut inner = engine.inner.lock();
            inner.session.as_mut().unwrap().active = "b".to_string();
        }
        let mut switched = None;
        for _ in 0..100 {
            engine.drain_tick();
            while let Ok(env) = rx.try_recv() {
                if let Event::Status {
                    active_encode: Some(ae),
                    ..
                } = &env.params
                {
                    switched = Some(ae.clone());
                }
            }
            let still = engine
                .inner
                .lock()
                .session
                .as_ref()
                .is_some_and(|s| s.draining);
            if !still {
                break;
            }
        }
        let ae = switched.expect("a streaming status after the switch");
        assert_eq!(
            ae.active_input.as_deref(),
            Some("b"),
            "the next status frame follows the switch-input"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Todo 10: a bare status with no active session (the terminal Idle after stop)
    // never reports encode state — active_encode stays None.
    #[tokio::test]
    async fn idle_status_after_stop_carries_no_active_encode() {
        use cerastream_ipc::engine::EngineControl;
        use cerastream_ipc::events::Event;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP idle_status_after_stop_carries_no_active_encode: gst init failed");
            return;
        }
        let transport: Arc<dyn Transport> = Arc::new(LinkTransport::new(true));
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        engine.set_bus(bus);

        let mut session = Session::fake(transport);
        session.encode_decoder = Some("mppvideodec".to_string());
        {
            let mut inner = engine.inner.lock();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        engine.stop(None).await.expect("stop succeeds");

        let mut saw_idle = false;
        while let Ok(env) = rx.try_recv() {
            if let Event::Status {
                state,
                streaming,
                active_encode,
                ..
            } = &env.params
            {
                if *state == StreamState::Idle {
                    saw_idle = true;
                    assert!(!*streaming);
                    assert!(
                        active_encode.is_none(),
                        "an idle status must not carry active_encode"
                    );
                }
            }
        }
        assert!(saw_idle, "stop() publishes a terminal Idle status");
    }

    // T3: a network session's incoming codec resolves AFTER the initial streaming
    // status. The resolver records it into the shared session slot and publishes
    // exactly ONE fresh status carrying it — self-repairing the late-resolution gap.
    #[test]
    fn network_input_codec_late_resolution_publishes_once_and_self_repairs() {
        use cerastream_ipc::events::Event;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP network_input_codec_late_resolution: gst init failed");
            return;
        }

        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let mut session = Session::fake(Arc::new(LinkTransport::new(true)));
        session.encode_codec = "h265".to_string();
        session.active = "srt".to_string();
        let slot = Arc::clone(&session.input_codec);

        let initial = session.active_encode();
        assert!(
            initial.input_codec.is_none(),
            "initial status has no input_codec before the caps resolve"
        );
        bus.publish(streaming_status(
            Some(session.active.clone()),
            "srt".to_string(),
            initial,
        ));
        let first = rx.try_recv().expect("initial status published");
        match &first.params {
            Event::Status { active_encode, .. } => assert!(
                active_encode.as_ref().unwrap().input_codec.is_none(),
                "the initial status must omit input_codec"
            ),
            other => panic!("expected a status, got {other:?}"),
        }

        let cell = NetworkCodecCell::new(
            Arc::clone(&slot),
            Some(bus.clone()),
            Some("srt".to_string()),
            "srt".to_string(),
            session.active_encode(),
        );
        cell.resolve("h264".to_string());

        let mut repairs = Vec::new();
        while let Ok(env) = rx.try_recv() {
            if let Event::Status {
                active_encode: Some(ae),
                ..
            } = &env.params
            {
                repairs.push(ae.clone());
            }
        }
        assert_eq!(repairs.len(), 1, "exactly one self-repair status publish");
        assert_eq!(repairs[0].input_codec.as_deref(), Some("h264"));

        assert_eq!(
            session.active_encode().input_codec.as_deref(),
            Some("h264"),
            "the session slot now reports the resolved incoming codec"
        );

        cell.resolve("h265".to_string());
        assert!(
            rx.try_recv().is_err(),
            "a second resolution must not publish again"
        );
        assert_eq!(slot.lock().clone(), Some("h264".to_string()));
    }

    // T3 QA-failure guard: a raw (v4l2) capture leaves input_codec absent and
    // installs no network resolver, so no self-repair status is ever published.
    #[test]
    fn raw_capture_reports_no_input_codec_and_no_extra_publish() {
        use cerastream_ipc::events::Event;
        use cerastream_ipc::EventBus;

        if gstreamer::init().is_err() {
            eprintln!("SKIP raw_capture_reports_no_input_codec: gst init failed");
            return;
        }

        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        engine.set_bus(bus);

        let session = Session::fake(Arc::new(LinkTransport::new(true)));
        assert!(
            session.active_encode().input_codec.is_none(),
            "a raw capture must not report an input_codec"
        );
        session.reconnect_request.store(true, Ordering::Release);
        {
            let mut inner = engine.inner.lock();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        engine.reconnect_tick();

        let mut statuses = 0;
        while let Ok(env) = rx.try_recv() {
            if let Event::Status {
                active_encode: Some(ae),
                ..
            } = &env.params
            {
                statuses += 1;
                assert!(
                    ae.input_codec.is_none(),
                    "a raw capture status must never carry input_codec"
                );
            }
        }
        assert_eq!(
            statuses, 1,
            "only the reconnect status — no self-repair publish for a raw capture"
        );
    }
}

/// Todo 8 — dynamic capture-format resolution + canonical input ids. Pure and
/// hardware-free: the format matrix, the explicit-override rule, the intent
/// reverse-map, the engine-typed device kind, and the `list-devices` ⊆
/// `switch-input` id-namespace contract (no GStreamer, no devices required).
#[cfg(test)]
mod capture_source_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use cerastream_core::config::Config;
    use cerastream_core::graph::{
        self, AudioCodec, EncodeSpec, Overrides, PlatformProfile, Resolution, Role, SourceKind,
        VideoCodec,
    };
    use cerastream_core::sources::{
        CapsEntry, CapsSummary, DeviceRegistry, DiscoveredDevice, InputKind, NullSink,
        PlatformHints, SourceSpec, SRT_INGEST_DEFAULT_PORT,
    };
    use cerastream_hal::{DecoderCodec, HardwareKind};
    use cerastream_ipc::engine::EngineControl;
    use cerastream_ipc::error::EngineError;
    use cerastream_ipc::messages::{AudioConfig, CaptureDeviceKind, MediaClass};

    use super::{
        auto_input_kind, build_encode_tail_spec, capture_family_from_caps,
        capture_input_codec_token, capture_intent_from_pipeline, capture_video_devices,
        device_capture_kind, explicit_input_kind, input_kind_decoder_codec,
        install_predecode_codec_sniffer, leg_output_caps, make, network_embedded_audio_enabled,
        network_input_codec_token, network_leg, network_source_elements, resolve_input_kind,
        resolve_network_audio_branch, CaptureFamily, CaptureIntent, Engine, NetworkCodecCell,
    };

    fn caps_with(media: &[&str]) -> CapsSummary {
        let entries: Vec<CapsEntry> = media
            .iter()
            .map(|m| CapsEntry::new(m).dims(1920, 1080).framerate("30/1"))
            .collect();
        CapsSummary::from_entries(&entries)
    }

    fn video(name: &str, path: &str, media: &[&str]) -> DiscoveredDevice {
        DiscoveredDevice::video(name, path).with_caps(caps_with(media))
    }

    fn registry_with_all(devices: Vec<DiscoveredDevice>) -> DeviceRegistry {
        let mut r = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let now = Instant::now();
        for d in devices {
            r.observe_added(d, now);
        }
        r.flush(now);
        r
    }

    #[test]
    fn format_matrix_prefers_uvc_h265_then_h264_then_mjpeg_then_raw() {
        use CaptureFamily::{Mjpeg, Raw, UvcH264, UvcH265};
        let cases: &[(&[&str], Option<CaptureFamily>)] = &[
            (
                &["video/x-h265", "video/x-h264", "image/jpeg", "video/x-raw"],
                Some(UvcH265),
            ),
            (
                &["video/x-h264", "image/jpeg", "video/x-raw"],
                Some(UvcH264),
            ),
            (&["image/jpeg", "video/x-raw"], Some(Mjpeg)),
            (&["video/x-h265", "video/x-raw"], Some(UvcH265)),
            (&["video/x-h264"], Some(UvcH264)),
            (&["image/jpeg"], Some(Mjpeg)),
            (&["video/x-raw"], Some(Raw)),
            (&[], None),
            (&["audio/x-raw"], None),
        ];
        for (media, want) in cases {
            assert_eq!(
                capture_family_from_caps(&caps_with(media)),
                *want,
                "{media:?}"
            );
        }
    }

    #[test]
    fn explicit_pipeline_id_overrides_auto_format_resolution() {
        // A dual-codec libuvch264 camera: both compressed codecs advertised.
        let device = video(
            "USB Capture",
            "/dev/video0",
            &["video/x-h264", "video/x-h265", "image/jpeg", "video/x-raw"],
        );
        let ovr = Overrides::default();

        // Auto + H.265 output codec-matches to the H.265 capture (layer A).
        let auto = auto_input_kind(&device, &ovr, VideoCodec::H265).expect("auto resolves");
        assert!(
            matches!(auto, InputKind::UvcH265 { .. }),
            "auto codec-matches H.265 output: {auto:?}"
        );

        let forced = explicit_input_kind(SourceKind::UsbMjpeg, &device, &ovr, VideoCodec::H264)
            .expect("mjpeg");
        assert!(
            matches!(forced, InputKind::Mjpeg { .. }),
            "explicit usb_mjpeg id overrides the caps-preferred family: {forced:?}"
        );

        // Explicit libuvch264 + H.264 output codec-matches to the H.264 capture.
        let via_intent = resolve_input_kind(
            CaptureIntent::Explicit(SourceKind::LibuvcH264),
            &device,
            &ovr,
            VideoCodec::H264,
        )
        .expect("explicit via intent");
        assert!(
            matches!(via_intent, InputKind::UvcH264 { .. }),
            "{via_intent:?}"
        );
    }

    #[test]
    fn auto_input_kind_typed_errors_without_usable_video_caps() {
        let device = video("Cam", "/dev/video0", &["audio/x-raw"]);
        assert!(matches!(
            auto_input_kind(&device, &Overrides::default(), VideoCodec::H264),
            Err(EngineError::ParamsInvalid(_))
        ));
    }

    #[test]
    fn capture_intent_maps_test_auto_explicit_and_rejects_garbage() {
        for alias in ["", "test", "test_pattern", "generic_test_pattern"] {
            assert_eq!(
                capture_intent_from_pipeline(alias).unwrap(),
                CaptureIntent::TestPattern,
                "{alias}"
            );
        }
        for alias in ["usb", "auto"] {
            assert_eq!(
                capture_intent_from_pipeline(alias).unwrap(),
                CaptureIntent::Auto,
                "{alias}"
            );
        }
        assert_eq!(
            capture_intent_from_pipeline("usb_mjpeg").unwrap(),
            CaptureIntent::Explicit(SourceKind::UsbMjpeg)
        );
        assert_eq!(
            capture_intent_from_pipeline("libuvc_h264").unwrap(),
            CaptureIntent::Explicit(SourceKind::LibuvcH264)
        );
        assert!(matches!(
            capture_intent_from_pipeline("totally-bogus-id"),
            Err(EngineError::ParamsInvalid(_))
        ));
    }

    #[test]
    fn decoder_codec_maps_compressed_families_only() {
        let h264 = InputKind::UvcH264 {
            index: None,
            resolution: None,
            framerate: None,
            profile_high: false,
        };
        let h265 = InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        };
        let mjpeg = InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        };
        assert_eq!(input_kind_decoder_codec(&h264), Some(DecoderCodec::H264));
        assert_eq!(input_kind_decoder_codec(&h265), Some(DecoderCodec::H265));
        assert_eq!(input_kind_decoder_codec(&mjpeg), Some(DecoderCodec::Mjpeg));
        assert_eq!(
            input_kind_decoder_codec(&InputKind::Camlink { device: None }),
            None
        );
        assert_eq!(
            input_kind_decoder_codec(&InputKind::HdmiV4l2 {
                device: "/dev/hdmirx".into()
            }),
            None
        );
    }

    // T3: the compressed-capture leg reports its incoming codec from the static
    // input-kind mapping; a raw capture (Camlink/HDMI) reports none.
    #[test]
    fn capture_input_codec_token_maps_compressed_and_absent_for_raw() {
        let h264 = InputKind::UvcH264 {
            index: None,
            resolution: None,
            framerate: None,
            profile_high: false,
        };
        let h265 = InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        };
        let mjpeg = InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        };
        assert_eq!(capture_input_codec_token(&h264).as_deref(), Some("h264"));
        assert_eq!(capture_input_codec_token(&h265).as_deref(), Some("h265"));
        assert_eq!(capture_input_codec_token(&mjpeg).as_deref(), Some("mjpeg"));
        assert_eq!(
            capture_input_codec_token(&InputKind::Camlink { device: None }),
            None
        );
        assert_eq!(
            capture_input_codec_token(&InputKind::HdmiV4l2 {
                device: "/dev/hdmirx".into()
            }),
            None
        );
    }

    // T3: the network pre-decode token maps encoded media types to a clean codec
    // token and REJECTS raw/container caps — so a decoded raw pad is never mistaken
    // for a codec (the SRT trap).
    #[test]
    fn network_input_codec_token_maps_encoded_and_rejects_raw() {
        use std::str::FromStr;
        if gstreamer::init().is_err() {
            eprintln!("SKIP network_input_codec_token: gst init failed");
            return;
        }
        let cases: &[(&str, Option<&str>)] = &[
            ("video/x-h264", Some("h264")),
            ("video/x-h265", Some("h265")),
            ("image/jpeg", Some("mjpeg")),
            ("video/mjpeg", Some("mjpeg")),
            ("video/x-raw", None),
            ("audio/x-raw", None),
            ("video/mpegts", None),
        ];
        for (caps_str, expected) in cases {
            let caps = gstreamer::Caps::from_str(caps_str).expect("caps parse");
            assert_eq!(
                network_input_codec_token(&caps).as_deref(),
                *expected,
                "{caps_str}"
            );
        }
    }

    // T3 crux: the SRT leg is `srtsrc -> decodebin`, whose pad-added exposes only
    // DECODED pads. This proves the pre-decode `autoplug-continue` sniffer captures
    // the encoded token for BOTH codecs (a hardcoded token would fail one case) and
    // never resolves on a raw pad.
    #[test]
    fn srt_predecode_sniffer_captures_both_codecs_not_raw() {
        use std::str::FromStr;

        use cerastream_ipc::events::ActiveEncode;
        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP srt_predecode_sniffer: gst init failed");
            return;
        }
        for f in ["srtsrc", "decodebin", "identity"] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP srt_predecode_sniffer: '{f}' unavailable");
                return;
            }
        }

        let base_encode = ActiveEncode {
            codec: "h264".to_string(),
            resolution: "1920x1080".to_string(),
            framerate: 30.0,
            active_input: Some("srt".to_string()),
            decoder: None,
            input_codec: None,
            passthrough: Some(false),
            gop_probe_outcome: Some("skipped".to_string()),
            gop_probe_ms: None,
            frames_emitted: None,
            pipeline_playing: None,
        };

        let emit = |caps_str: &str| -> Option<String> {
            let (_src, demux) = network_source_elements(&InputKind::SrtIngest {
                port: SRT_INGEST_DEFAULT_PORT,
            })
            .expect("srt ingest elements");
            assert_eq!(demux.factory().expect("factory").name(), "decodebin");
            let slot = Arc::new(parking_lot::Mutex::new(None));
            let cell = Arc::new(NetworkCodecCell::new(
                Arc::clone(&slot),
                None,
                None,
                String::new(),
                base_encode.clone(),
            ));
            install_predecode_codec_sniffer(&demux, &cell);
            let dummy = make("identity").expect("identity element");
            let pad = dummy.static_pad("src").expect("identity src pad");
            let caps = gstreamer::Caps::from_str(caps_str).expect("caps parse");
            let _cont: bool = demux.emit_by_name("autoplug-continue", &[&pad, &caps]);
            let token = slot.lock().clone();
            token
        };

        assert_eq!(
            emit("video/x-h264").as_deref(),
            Some("h264"),
            "SRT H.264 resolves pre-decode"
        );
        assert_eq!(
            emit("video/x-h265").as_deref(),
            Some("h265"),
            "SRT H.265 resolves pre-decode"
        );
        assert_eq!(
            emit("video/x-raw"),
            None,
            "a decoded raw pad must never resolve input_codec"
        );
    }

    #[test]
    fn device_kind_classifies_by_caps_and_driver_never_the_name() {
        assert_eq!(
            device_capture_kind(&video("Cam", "/dev/video0", &["video/x-h265"])),
            CaptureDeviceKind::UvcH265
        );
        assert_eq!(
            device_capture_kind(&video("Cam", "/dev/video0", &["video/x-h264"])),
            CaptureDeviceKind::UvcH264
        );
        assert_eq!(
            device_capture_kind(&video("Cam", "/dev/video0", &["image/jpeg"])),
            CaptureDeviceKind::Mjpeg
        );

        // A USB "HDMI to USB-C" dongle delivering raw: HDMI is in the NAME but with
        // no hdmirx kernel driver it must be classified USB (Camlink), not HDMI.
        let rode = video("RODE HDMI to USB-C", "/dev/video0", &["video/x-raw"]);
        assert_eq!(device_capture_kind(&rode), CaptureDeviceKind::Camlink);

        // A real HDMI-RX capture is identified by its kernel driver.
        let hdmi =
            video("HDMI Capture", "/dev/video0", &["video/x-raw"]).with_hints(PlatformHints {
                driver: Some("rk_hdmirx".into()),
                ..Default::default()
            });
        assert_eq!(device_capture_kind(&hdmi), CaptureDeviceKind::Hdmi);

        assert_eq!(
            device_capture_kind(&DiscoveredDevice::audio("Mic", "hw:1")),
            CaptureDeviceKind::Audio
        );
    }

    #[tokio::test]
    async fn list_devices_ids_are_all_accepted_switch_input_targets() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let devices = vec![
            video("Cam H264", "/dev/video0", &["video/x-h264"]),
            video("Cam MJPEG", "/dev/video2", &["image/jpeg"]),
            video("Cam Raw", "/dev/video4", &["video/x-raw"]),
            DiscoveredDevice::audio("Mic", "hw:1"),
        ];
        *engine.device_registry.lock().unwrap() = registry_with_all(devices);

        let listed = engine.list_devices(None).await.expect("list-devices ok");

        // The switch-input / start.input_id targets a real-capture session accepts:
        // every discovered video device id, plus the built-in test-pattern legs.
        let mut accepted: std::collections::HashSet<String> =
            capture_video_devices(&engine.device_registry.lock().unwrap())
                .iter()
                .map(|d| d.id.clone())
                .collect();
        accepted.insert("a".to_string());
        accepted.insert("b".to_string());

        let video_ids: Vec<String> = listed
            .devices
            .iter()
            .filter(|d| d.media_class == MediaClass::Video)
            .map(|d| d.input_id.clone())
            .collect();
        assert_eq!(video_ids.len(), 3, "three video devices advertised");
        for id in &video_ids {
            assert!(
                accepted.contains(id),
                "list-devices id {id} is not an accepted switch-input target"
            );
        }
        assert!(video_ids.contains(&"/dev/video0".to_string()));
        assert!(video_ids.contains(&"/dev/video4".to_string()));
    }

    #[test]
    fn uvc_h264_capture_leg_plus_encode_tail_is_source_decode_ladder_encode() {
        let out = leg_output_caps(&Overrides::default());
        let leg = graph::build_capture_leg(
            &SourceSpec::build(InputKind::UvcH264 {
                index: Some(0),
                resolution: Some(Resolution::P1080),
                framerate: None,
                profile_high: false,
            }),
            Some("mppvideodec"),
            &out,
        );
        let lf: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
        let src = lf
            .iter()
            .position(|&e| e == "libuvch264src")
            .expect("source");
        let dec = lf
            .iter()
            .position(|&e| e == "mppvideodec")
            .expect("ladder decoder");
        assert!(src < dec, "source precedes the ladder decoder: {lf:?}");

        let base = graph::build(
            PlatformProfile::Rk3588,
            SourceKind::TestPattern,
            EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
            &Overrides::default(),
        )
        .expect("rk3588 encode base builds");
        let tail = build_encode_tail_spec(&base, VideoCodec::H265).expect("encode tail");
        let enc = tail
            .role_index(Role::Encoder)
            .expect("tail carries the encoder");
        assert_eq!(
            tail.elements[enc].factory, "mpph265enc",
            "the leg feeds the shared hardware H.265 encoder through the switch"
        );
    }

    #[test]
    fn raw_family_leg_carries_no_decoder() {
        let leg = graph::build_capture_leg(
            &SourceSpec::build(InputKind::Camlink { device: None }),
            None,
            "video/x-raw,format=I420,width=640,height=480,framerate=30/1",
        );
        let lf: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
        assert_eq!(lf.first(), Some(&"v4l2src"), "{lf:?}");
        assert!(
            !lf.iter().any(|&e| e.ends_with("dec")),
            "no decode stage: {lf:?}"
        );
    }

    #[test]
    fn network_leg_maps_only_rtmp_and_srt_intents() {
        assert_eq!(
            network_leg(CaptureIntent::Explicit(SourceKind::RtmpLocalhost)),
            Some((SourceKind::RtmpLocalhost, InputKind::RtmpLocalhost))
        );
        assert_eq!(
            network_leg(CaptureIntent::Explicit(SourceKind::SrtPort4000)),
            Some((
                SourceKind::SrtPort4000,
                InputKind::SrtIngest {
                    port: SRT_INGEST_DEFAULT_PORT
                }
            ))
        );
        assert_eq!(network_leg(CaptureIntent::Explicit(SourceKind::Hdmi)), None);
        assert_eq!(network_leg(CaptureIntent::TestPattern), None);
        assert_eq!(network_leg(CaptureIntent::Auto), None);
    }

    #[test]
    fn embedded_audio_gates_on_network_kind_and_absent_device() {
        let rtmp = InputKind::RtmpLocalhost;
        let srt = InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        };
        let hdmi = InputKind::HdmiV4l2 {
            device: "/dev/hdmirx".into(),
        };

        assert!(network_embedded_audio_enabled(&rtmp, None));
        assert!(network_embedded_audio_enabled(&srt, None));
        assert!(network_embedded_audio_enabled(
            &rtmp,
            Some(&AudioConfig::default())
        ));
        // A blank/whitespace device is not a real ALSA selection — still embedded.
        assert!(network_embedded_audio_enabled(
            &rtmp,
            Some(&AudioConfig {
                device: Some("  ".into()),
                ..Default::default()
            })
        ));

        assert!(!network_embedded_audio_enabled(
            &rtmp,
            Some(&AudioConfig {
                device: Some("hw:1".into()),
                ..Default::default()
            })
        ));
        assert!(!network_embedded_audio_enabled(&hdmi, None));
    }

    #[test]
    fn network_audio_branch_resolves_encoder_and_parser_by_codec() {
        let default = resolve_network_audio_branch(None);
        assert_eq!(default.encoder, "voaacenc");
        assert_eq!(default.parser, "aacparse");

        let opus = resolve_network_audio_branch(Some(&AudioConfig {
            codec: Some("opus".into()),
            ..Default::default()
        }));
        assert_eq!(opus.encoder, "opusenc");
        assert_eq!(opus.parser, "opusparse");

        let aac = resolve_network_audio_branch(Some(&AudioConfig {
            codec: Some("aac".into()),
            ..Default::default()
        }));
        assert_eq!(aac.encoder, "voaacenc");
        assert_eq!(aac.parser, "aacparse");
    }

    #[test]
    fn network_source_elements_builds_srtsrc_caller_for_srt_ingest() {
        use gstreamer::prelude::*;

        if gstreamer::init().is_err() {
            eprintln!("SKIP network_source_elements_builds_srtsrc_caller: gstreamer init failed");
            return;
        }
        for f in ["srtsrc", "decodebin"] {
            if gstreamer::ElementFactory::find(f).is_none() {
                eprintln!("SKIP network_source_elements_builds_srtsrc_caller: '{f}' unavailable");
                return;
            }
        }

        let (source, demux) = network_source_elements(&InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        })
        .expect("srt ingest source elements");

        assert_eq!(source.factory().expect("factory").name(), "srtsrc");
        assert_eq!(demux.factory().expect("factory").name(), "decodebin");
        assert_eq!(
            source.property::<String>("uri"),
            "srt://127.0.0.1:4001?streamid=read:publish/live"
        );
        assert!(
            !source.property::<bool>("wait-for-connection"),
            "wait-for-connection must be off so a down publisher never blocks PLAYING"
        );
    }
}
