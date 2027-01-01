//! The eight v1 control methods + the `hello` handshake (schema.md "v1 messages").
//!
//! Contract: `docs/adr/schema.md`. CeraUI mirrors it in Zod:
//! <https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream>.
//! Field names are domain-level snake_case (never engine internals).

use serde::{Deserialize, Serialize};

mod audio_mix;
pub use audio_mix::{
    AudioInputConfig, AudioLaunch, AudioMixCaps, AudioMixState, AudioMixUpdate, GetAudioMixResult,
    SessionAudio, SetAudioMixParams, SetAudioMixResult,
};
mod meter_targets;
pub use meter_targets::{MeterTarget, SetMeterTargetsParams, SetMeterTargetsResult};
mod switch_audio;
pub use switch_audio::{SwitchAudioParams, SwitchAudioResult};

pub use crate::capture_device::{
    CaptureCap, CaptureDevice, CaptureMode, ListDevicesParams, ListDevicesResult,
};
pub use crate::config_change::{
    AckChangeReceiptResult, ChangeConfigParams, ChangeConfigResult, ChangeReceipt,
    ChangeReceiptKey, ConfigChangePhase, REASON_TEARDOWN_TIMEOUT,
};
pub use crate::device_class::{CaptureDeviceKind, DeviceTransport};
use crate::events::FailoverRatePolicy;

/// `skip_serializing_if` predicate for a `bool` that defaults `false`: keeps an
/// additive flag off the wire (legacy-byte-identical) unless it is `true`.
pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

/// Clamp a signed audio A/V-sync delay to `±AUDIO_DELAY_MAX_MS`. The signed
/// `audio.delay_ms` / `reload-config.audio.delay_ms_signed` fields (0.4.0) allow a
/// negative delay (audio earlier); this bounds either direction to the same
/// magnitude the legacy unsigned `reload-config.audio.delay_ms` caps at.
#[must_use]
pub fn clamp_audio_delay_ms_signed(delay_ms: i32) -> i32 {
    let max = crate::constants::AUDIO_DELAY_MAX_MS as i32;
    delay_ms.clamp(-max, max)
}

// ---- shared domain enums (schema.md "v1 messages" shared fragments) ----

/// Stream lifecycle state (`streamStateSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamState {
    /// Not streaming; the engine is up but no pipeline is running.
    Idle,
    /// Pipeline is coming up (connecting transport, negotiating caps).
    Starting,
    /// Actively streaming.
    Streaming,
    /// Tearing the pipeline down.
    Stopping,
}

/// Input-switch mode (`inputModeSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputMode {
    /// Operator-driven switching only (the default).
    #[default]
    Manual,
    /// Engine may switch inputs automatically (failover policy).
    Auto,
}

/// Bitrate balancer algorithm, re-used from ceracoder (`balancerAlgorithmSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BalancerAlgorithm {
    /// Adaptive bitrate control (the default).
    #[default]
    Adaptive,
    /// Fixed bitrate — no dynamic adjustment.
    Fixed,
    /// Additive-increase / multiplicative-decrease control.
    Aimd,
}

/// Same-codec video passthrough policy (`videoPassthroughSchema`). Additive
/// (0.5.0): selects whether the engine muxes a compressed capture straight into
/// the program (no decode/re-encode) or always transcodes. Absent ⇒ `auto`.
///
/// - `on` (0.32.0, feature `video-passthrough-on`): the operator turned
///   passthrough on knowing the camera sets the bitrate. Passthrough ONLY when
///   the session is not under adaptive bonded bitrate control (a fixed-bitrate
///   session) AND every eligibility gate holds; anything else transcodes,
///   naming why in `route_reason`. Never a start failure.
/// - `auto` (default), `force` and `off`: always transcode; the GOP preflight is
///   not run. CeraUI up to 2026.11.7 sends `auto` on every Start and a saved
///   `force` as it is, and no engine before 0.32.0 ever passed either through,
///   so neither may stream the camera's own bitrate. Codec-matched capture still
///   applies, so the transcode is same-codec decode→encode, never cross-codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoPassthrough {
    /// Always transcode (the pre-0.32.0 behavior of every engine).
    #[default]
    Auto,
    /// Always transcode, like `auto`.
    Force,
    /// Always transcode (never passthrough).
    Off,
    /// Passthrough when adaptive bitrate is inactive and eligibility holds.
    On,
}

/// Hardware-compositor layout preset (`compositionLayoutSchema`). The wire
/// values are the exact `rgacompositor.layout` enum nicks. `custom` is accepted
/// on the wire but requires separately negotiated geometry support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompositionLayout {
    PipTopRight,
    PipTopLeft,
    PipBottomRight,
    PipBottomLeft,
    PbpLeftRight,
    PbpTopBottom,
    Custom,
}

impl CompositionLayout {
    /// Exact GObject enum nick accepted by `rgacompositor.layout`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PipTopRight => "pip-top-right",
            Self::PipTopLeft => "pip-top-left",
            Self::PipBottomRight => "pip-bottom-right",
            Self::PipBottomLeft => "pip-bottom-left",
            Self::PbpLeftRight => "pbp-left-right",
            Self::PbpTopBottom => "pbp-top-bottom",
            Self::Custom => "custom",
        }
    }
}

/// Optional composition session request (`compositionConfigSchema`). Presence
/// selects the two-leg `rgacompositor` mode; absence preserves switching mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositionConfig {
    /// Device/input identifier for the secondary capture leg.
    pub secondary_input_id: String,
    /// PiP/PbP preset written to the live compositor element.
    pub layout: CompositionLayout,
    /// Secondary-pad global alpha. Absent uses the element default (`1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alpha: Option<f64>,
    /// Free inset geometry; fractions of the output frame, absent on legacy callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<CompositionRect>,
}

/// Free inset position and size as fractions of the output frame from 0 to 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositionRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Which control surface owns the running bitrate, reported additively on a
/// `set-bitrate` / `reload-config` response so a caller can tell an APPLIED
/// bitrate change from one the engine could not honor (`bitrateControlSchema`).
///
/// - `encoder`: a live encoder owns the bitrate — the request was applied
///   (today's transcode behavior; the response's existing fields are authoritative).
/// - `source-fixed`: a same-codec PASSTHROUGH graph is active, so there is no
///   engine encoder to drive — the capture device fixes the bitrate and the
///   request was NOT applied (paired with `reason: "passthrough"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BitrateControl {
    /// A live encoder owns the bitrate; the request was applied.
    Encoder,
    /// A passthrough graph fixes the bitrate at the source; not applied.
    SourceFixed,
}

/// Capture media class (`mediaClassSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaClass {
    /// A video capture device/leg.
    Video,
    /// An audio capture device/leg.
    Audio,
}

/// Preview tier (`previewTierSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewTier {
    /// Device/LAN tier: encoded access units over the preview WebSocket.
    Webcodecs,
    /// Remote tier: WebRTC media path (attach-on-demand).
    Webrtc,
}

// ---- hello handshake (mandatory first call) ----

pub use crate::stream_history::{PreviousStream, PreviousStreamEnd};

/// `hello` params (`helloParamsSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloParams {
    /// Protocol major the client speaks, e.g. `"cerastream-ipc/1"`.
    pub protocol: String,
    /// Client name/version, e.g. `"ceraui-backend/2026.6.0"`.
    pub client: String,
}

/// `hello` result (`helloResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    /// Protocol major the server speaks, e.g. `"cerastream-ipc/1"`.
    pub protocol: String,
    /// Wire schema version (`SCHEMA_VERSION`).
    pub schema_version: String,
    /// cerastream CalVer build string.
    pub engine_version: String,
    /// Identity of this engine process; absent on older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<uuid::Uuid>,
    /// Last published Stop evidence loaded at startup, never live state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_stream: Option<PreviousStream>,
}

// ---- config sub-schemas (canonical; reused by `start`) ----

/// SRT transport config (`srtConfigSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SrtConfig {
    /// SRT relay hostname or IP.
    pub host: String,
    /// SRT relay port (1–65535).
    pub port: u16,
    /// Optional SRT stream id (`SRTO_STREAMID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streamid: Option<String>,
    /// SRT receive latency in milliseconds. Continuous operator control wired to
    /// `SRTO_LATENCY`, applied on (re)connect (NOT a live mid-stream mutation).
    pub latency_ms: u32,
    /// Receiver-advertised latency ceiling (ms). When present, `latency_ms` is
    /// clamped to it before reaching `SRTO_LATENCY`. Additive (v1); absent on
    /// legacy callers ⇒ no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_max_ms: Option<u32>,
    /// Use the reduced (1128-byte) payload size instead of the full 1316.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduced_packet_size: Option<bool>,
    /// SRT FEC packet-filter config (the sender full config string, e.g.
    /// `fec,layout:staircase,rows:10,cols:10,arq:onreq`). Wired to
    /// `SRTO_PACKETFILTER` on (re)connect, but ONLY when
    /// [`Self::receiver_supports_fec`] is also `true`. Additive (v1); `None` ⇒
    /// FEC off (legacy callers omit it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fec: Option<String>,
    /// Whether the receiver is affirmatively known to support FEC. The device is
    /// the SRT initiator, so a packet filter set against an unknown/manual
    /// receiver risks a hard `SRT_REJ_FILTER` reject — FEC is gated on this flag
    /// (G2). Additive (v1); defaults `false` and stays off the wire when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub receiver_supports_fec: bool,
}

/// Bitrate / balancer config (`bitrateConfigSchema`). `balancer` defaults to
/// `adaptive` (matching the Zod `.default("adaptive")`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BitrateConfig {
    /// Lower bound for the adaptive bitrate loop, in kbps.
    pub min_bitrate: u32,
    /// Upper bound (ceiling) for the bitrate loop, in kbps.
    pub max_bitrate: u32,
    /// Balancer algorithm; defaults to `adaptive`.
    #[serde(default)]
    pub balancer: BalancerAlgorithm,
}

/// Requested egress video codec (`videoCodecSchema`). Additive (0.4.0): absent
/// ⇒ the engine picks its platform default (H.265 on hardware profiles, H.264
/// generic). The wire values are the codec id strings the encoder capabilities
/// also advertise (`"h264"`, `"h265"`) — never an encoder element name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    H265,
    /// AV1 is recognized at the boundary so the engine can return the stable
    /// `codec-unsupported` ParamsInvalid refusal instead of a generic parse error.
    Av1,
}

/// How the program's audio track is sourced (`audioModeSchema`). Additive
/// (0.6.0): a discriminator that replaces the old "guess from `device`" logic so
/// pseudo-sources (`No audio`, `Pipeline default`) are never leaked into
/// [`AudioConfig::device`] as bogus ALSA ids.
///
/// - `none`: NO audio branch at all — a video-only TS (explicit, tested).
/// - `default`: the engine default — embedded audio for a network source; the
///   selected device for a capture source when a `device` is present, else a
///   silent audio track (never a test tone).
/// - `device`: the selected ALSA leg — requires [`AudioConfig::device`]; a
///   busy/absent device is a typed start failure, never a silently audio-less
///   stream.
///
/// FIELD OMITTED ⇒ exact legacy inference preserved: a present `device` behaves
/// like `device`, a network source like `default`/embedded, otherwise `default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    /// No audio branch — a video-only program.
    None,
    /// Engine default: embedded (network) / selected device or silence (capture).
    Default,
    /// The selected ALSA capture device (requires `device`).
    Device,
}

/// Audio-capture backend vocabulary carried over IPC. Kept separate from the
/// engine-core enum so the public contract crate remains dependency-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBackendWire {
    /// Capture directly through ALSA (the rollback hatch).
    Alsa,
    /// Capture through PipeWire (the shipped default).
    Pipewire,
}

/// Audio config section of the unified engine config (`audioConfigSchema`).
/// Additive (0.4.0): every field is optional, so a legacy caller omits the whole
/// `audio` section and a 0.3.0 engine ignores it. `delay_ms` is the A/V-sync
/// delay in milliseconds, signed from birth — positive shifts audio later,
/// negative earlier — and is clamped to `±AUDIO_DELAY_MAX_MS`
/// ([`clamp_audio_delay_ms_signed`]) when applied.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Additive (0.23.0): explicit mix inputs; absent keeps select-one audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<AudioInputConfig>>,
    /// Additive: per-start backend override. Absent delegates to the engine's
    /// persisted `[audio] backend` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<AudioBackendWire>,
    /// Additive (0.6.0): how the program audio is sourced (none/default/device).
    /// Absent ⇒ legacy inference from `device`/source kind, so a pre-0.6.0 caller
    /// keeps working unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<AudioMode>,
    /// ALSA capture device id for the audio leg; absent ⇒ test-tone fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Audio encoder codec id (e.g. `"aac"`, `"opus"`); absent ⇒ engine default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// Signed A/V-sync delay in milliseconds (clamped to `±AUDIO_DELAY_MAX_MS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<i32>,
}

// ---- 1. start ----

/// Program shape, independent of the camera mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PictureShape {
    Widescreen,
    Vertical,
    MatchFeed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceOrientation {
    Landscape,
    Portrait,
}

/// Bound on a fresh Start, never supplied by a client or recomputed on Apply.
#[derive(Debug, Clone, PartialEq)]
pub struct OrientationOwner {
    /// Source-pad observations from the outgoing graph, not client presets.
    pub running: Vec<RunningCamera>,
    /// Established width, height and exact frame-rate fraction. Internal only.
    pub opened: Option<(u32, u32, u32, u32)>,
    pub id: String,
    pub identity: Option<String>,
    pub family: CaptureDeviceKind,
    /// `family` was cleared: the camera opens in its default next, on air or not.
    pub cleared: bool,
    pub resolution: Option<String>,
    pub framerate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunningCamera {
    pub id: String,
    pub identity: Option<String>,
    pub family: CaptureDeviceKind,
    pub mode: (u32, u32, u32, u32),
}

/// `start` params == the unified engine config (`cerastreamConfigSchema`), so the
/// wire shape and the persisted profile can never drift.
///
/// Additive (0.4.0): the optional `codec` / `resolution` / `framerate`
/// video-encode fields let CeraUI forward the operator's encode picks. All are
/// absent on a legacy caller (the engine keeps its own defaults). `resolution`
/// is the pixel form `"WxH"` (e.g. `"1920x1080"`, never a UI token like
/// `"1080p"`); `framerate` is an `f64` (e.g. `29.97`). Both are constrained to
/// the graph's realizable surface — a value the engine cannot realize is a typed
/// `cerastream.params.invalid`, never a silent nearest-fit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartParams {
    /// Pipeline id / profile name (NOT a Rust graph).
    pub pipeline: String,
    /// SRT transport configuration.
    pub srt: SrtConfig,
    /// Bitrate / balancer configuration.
    pub bitrate: BitrateConfig,
    /// Initial active input; defaults to the primary input when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    /// Additive (0.4.0): requested egress video codec; absent ⇒ platform default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<VideoCodec>,
    /// Additive (0.4.0): requested capture/encode resolution as `"WxH"` pixels;
    /// absent ⇒ source/platform default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Additive (0.4.0): requested capture/encode framerate in fps; absent ⇒
    /// source/platform default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<f64>,
    /// Additive (0.4.0): audio config section (device / codec / signed delay);
    /// absent ⇒ engine audio defaults (test-tone fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioConfig>,
    /// Additive (0.5.0; `on` 0.32.0): same-codec passthrough policy; absent ⇒
    /// [`VideoPassthrough::Auto`]. Only `on` can pass through, and CeraUI sends it
    /// only when `get-capabilities.features` lists `"video-passthrough-on"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_passthrough: Option<VideoPassthrough>,
    /// Additive (0.11.0): which MODE family of the selected device to capture in,
    /// naming a `list-devices.device.modes[].pipeline_kind`. Absent ⇒ the engine's
    /// own precedence pick (H.265 → H.264 → MJPEG → raw), which is what every
    /// pre-0.11.0 caller gets. This is the ONLY way to reach the non-precedence
    /// family of a dual-format camera — an Osmo's MJPEG ladder is unreachable
    /// without it. A family the device does not expose is a typed
    /// `cerastream.params.invalid`, never a silent fallback to the default mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_mode: Option<CaptureDeviceKind>,
    /// Additive (0.14.0): one secondary capture leg composited with the primary
    /// through `rgacompositor`. Absent preserves the legacy switching graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<CompositionConfig>,
    /// Absent on start resolves to `retime`; never changes a live policy implicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_rate_policy: Option<FailoverRatePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_shape: Option<PictureShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_orientation: Option<SourceOrientation>,
    #[serde(skip)]
    pub orientation_owner: Option<OrientationOwner>,
    /// The identity of the camera that `input_mode` and `pipeline` are chosen for.
    #[serde(skip)]
    pub format_owner: Option<String>,
}

/// `start` result (`startResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_size: Option<String>,
    /// Id of the started stream session.
    pub session_id: String,
    /// Stream state after `start` (`starting` or `streaming`).
    pub state: StreamState,
    #[serde(flatten)]
    pub session_audio: SessionAudio,
}

// ---- 2. stop ----

/// `stop` params (`stopParamsSchema`, optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StopParams {
    /// Optional human-readable reason recorded for the stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Additive (`lifecycle-authority`): stop only this engine stream identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<crate::start_attempt::StartAttemptId>,
    /// Additive (`lifecycle-authority`): why the caller stops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<crate::events::StopCause>,
    /// Restore idle preview settings if this exact change was not accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discard_change: Option<crate::config_change::ChangeAttemptId>,
}

/// `stop` result (`stopResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopResult {
    /// Stream state after `stop` (`idle`).
    pub state: StreamState,
    /// Additive (`lifecycle-authority`): the targeted identity, echoed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<crate::start_attempt::StartAttemptId>,
    /// Additive (`lifecycle-authority`): what a targeted Stop found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<TargetedStopOutcome>,
}

impl StopResult {
    /// An untargeted Stop's reply.
    #[must_use]
    pub fn idle() -> Self {
        Self {
            state: StreamState::Idle,
            attempt_id: None,
            outcome: None,
        }
    }
}

/// What a targeted `stop` found for its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetedStopOutcome {
    /// Released; nothing of the stream is left.
    Released,
    /// Stopped, but its release is still settling.
    Retiring,
    /// Its release failed; the slot stays fenced.
    Quarantined,
    /// A prepared id that never started; the reservation is removed.
    NotStarted,
    /// Not a stream this engine has; nothing changed.
    NotTarget,
}

// ---- 4. set-bitrate ----

/// `set-bitrate` params (`setBitrateParamsSchema`). `max_bitrate` is in kbps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetBitrateParams {
    /// New bitrate ceiling, in kbps.
    pub max_bitrate: u32,
}

/// The applied-bitrate object (`setBitrateResultSchema.applied`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedBitrate {
    /// The bitrate ceiling actually applied, in kbps.
    pub max_bitrate: u32,
}

/// `set-bitrate` result (`setBitrateResultSchema`).
///
/// Additive (0.5.0): `bitrate_control` + `reason` are new optional fields that
/// leave every existing field's meaning untouched. On a transcode session they
/// are absent (or `encoder`) and `applied` is authoritative; on a PASSTHROUGH
/// session there is no encoder to drive, so `applied` echoes the request but
/// `bitrate_control: source-fixed` + `reason: "passthrough"` report that the
/// change was NOT applied — the caller must not treat `applied` as effective.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetBitrateResult {
    /// The applied bitrate (post-clamp).
    pub applied: AppliedBitrate,
    /// Additive (0.5.0): which surface owns the bitrate; absent on legacy emitters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_control: Option<BitrateControl>,
    /// Additive (0.5.0): machine-stable non-applied reason (`"passthrough"`) when
    /// `bitrate_control` is `source-fixed`; absent when the change was applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result of `request-keyframe`, which takes no parameters and sends an upstream
/// force-key-unit event into the running encoder's src pad. `applied: true` means
/// the event was accepted; `applied: false` means it was refused. Acceptance is
/// not a synchronous guarantee that an IDR has been produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestKeyframeResult {
    pub applied: bool,
}

// ---- 4b. hdmirx.setEdidProfile (additive, not in `V1_METHODS`) ----

/// The HDMI-RX EDID profile the receiver advertises to its source
/// (`edidProfileSchema`).
///
/// Two named profiles, no free-form blob on the wire: an EDID is a checksummed
/// 256-byte structure whose contents the device owns, so the operator picks a
/// POLICY and the engine owns the bytes. `full` advertises everything the
/// receiver can carry; `robust-4k60` trims the advertisement to the modes that
/// survive a marginal cable at 4K60.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EdidProfile {
    /// Advertise the receiver's complete mode list (the engine default).
    #[default]
    #[serde(rename = "full")]
    Full,
    /// Advertise the reduced, link-margin-friendly 4K60 mode list.
    #[serde(rename = "robust-4k60")]
    Robust4k60,
}

impl EdidProfile {
    /// The wire token, for log lines and typed refusal messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Robust4k60 => "robust-4k60",
        }
    }
}

/// `hdmirx.setEdidProfile` params (`setEdidProfileParamsSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetEdidProfileParams {
    /// The profile to write and persist.
    pub profile: EdidProfile,
}

/// How the receiver settled after the EDID write (`edidSettleOutcomeSchema`).
///
/// The device projection in [`SetEdidProfileResult::devices`] is re-enumerated
/// only AFTER one of these is reached, so it can never be a pre-switch mode list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EdidSettleOutcome {
    /// HPD relock completed: the receiver reports a concrete signal again.
    Relocked,
    /// The bounded wait elapsed and the receiver reports no signal — an honest
    /// answer (nothing is plugged in, or the source has not re-driven the link),
    /// not a timeout to retry.
    NoSignal,
    /// The bounded wait elapsed and the receiver answered neither — it does not
    /// speak DV timings, its node could not be opened, or no HDMI-RX row exists.
    Unknown,
}

/// `hdmirx.setEdidProfile` result (`setEdidProfileResultSchema`).
///
/// Returned ONLY on a fully committed transaction: written, byte-verified,
/// persisted, and settled. Every failure path is an error response instead, so
/// `applied` is always `true` here, unlike `request-keyframe`, whose boolean
/// reports either acceptance or refusal of an encoder event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetEdidProfileResult {
    /// The profile now active on the receiver.
    pub profile: EdidProfile,
    /// The profile that was active before this call (the persisted value, or
    /// `full` when nothing was persisted yet).
    pub previous: EdidProfile,
    /// Always `true`; a non-applied attempt returns an error, never this result.
    pub applied: bool,
    /// How the receiver settled before the projection below was re-read.
    pub settle: EdidSettleOutcome,
    /// The post-settle `list-devices` projection, so a consumer never has to
    /// guess when the receiver's mode list became current.
    pub devices: Vec<CaptureDevice>,
}

// ---- 5. switch-input ----

/// `switch-input` params (`switchInputParamsSchema`). `mode` defaults to manual.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchInputParams {
    /// Device/input identifier from `list-devices`.
    pub input_id: String,
    /// Switch mode; defaults to `manual`.
    #[serde(default)]
    pub mode: InputMode,
}

/// `switch-input` result (`switchInputResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchInputResult {
    /// The input id now active.
    pub active_input: String,
    /// The mode now in effect.
    pub mode: InputMode,
}

// ---- 5b. switch-audio ---- (types in `switch_audio`, re-exported above)

// ---- 6. list-devices ---- (types in `crate::capture_device`, re-exported above)

// ---- 7. subscribe-events ----

/// An event topic (`eventTopicSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventTopic {
    /// Stream lifecycle/state changes.
    Status,
    /// Active input/audio switch notifications.
    Switch,
    /// Capture-device add/remove notifications.
    Device,
    /// Current encoder bitrate updates.
    Bitrate,
    /// SRT transport telemetry (RTT, send-buffer, loss).
    SrtStats,
    /// Runtime error events.
    Error,
    /// Preview-session lifecycle/signaling events.
    Preview,
    /// Always-on audio level meter (ADR-0007). Additive (Todo 21): per-channel
    /// RMS/peak dBFS from the idle sidecar or the streaming audio leg, or an
    /// `unavailable` marker — independent of the preview-scoped `audio-level` WS
    /// frame. Included by default unless an explicit topic list excludes it.
    AudioLevel,
    /// Transactional live config change (Todo 9): one `applying` then exactly one
    /// terminal phase per attempt. Included when `topics` is omitted.
    ConfigChange,
}

impl EventTopic {
    /// All nine topics, in schema.md order (the default subscription set). Each
    /// additive topic APPENDS, so every prior order and index is preserved.
    pub const ALL: [Self; 9] = [
        Self::Status,
        Self::Switch,
        Self::Device,
        Self::Bitrate,
        Self::SrtStats,
        Self::Error,
        Self::Preview,
        Self::AudioLevel,
        Self::ConfigChange,
    ];
}

/// `subscribe-events` params (`subscribeEventsParamsSchema`). Absent `topics`
/// means "all topics".
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SubscribeEventsParams {
    /// Topics to subscribe to; absent ⇒ all topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<EventTopic>>,
    /// Request one current lifecycle status when subscribing to `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<bool>,
    /// Additive (`lifecycle-authority`): receive only lifecycle status frames, and
    /// a fresh snapshot after any loss. Valid only with `snapshot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<bool>,
}

/// `subscribe-events` result (`subscribeEventsResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscribeEventsResult {
    /// The topics now subscribed for this connection.
    pub subscribed: Vec<EventTopic>,
}

// ---- 8. preview-session ----

/// `preview-session` params (`previewSessionParamsSchema`) — discriminated on `action`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum PreviewSessionParams {
    /// Start a preview session on the given tier.
    Start { tier: PreviewTier },
    /// Stop an existing preview session.
    Stop { session_id: String },
    /// WebRTC-only SDP/ICE signaling for an existing session.
    Signal {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ice: Option<serde_json::Value>,
    },
}

/// The transport descriptor inside a `preview-session` result — discriminated on `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PreviewTransport {
    /// Legacy WebCodecs descriptor retained for v1 compatibility.
    UdsBinary {
        /// Frozen path (`/run/cerastream/preview.sock`), never bound by the engine.
        socket: String,
    },
    /// WebRTC media path (remote tier); carries the answer SDP when available.
    Webrtc {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp: Option<String>,
    },
}

/// `preview-session` result (`previewSessionResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewSessionResult {
    /// Id of the preview session.
    pub session_id: String,
    /// The tier this session was opened on.
    pub tier: PreviewTier,
    /// How the client reaches the preview media.
    pub transport: PreviewTransport,
}

mod capabilities;
pub use capabilities::{
    AudioBackendsCaps, BitrateRangeCaps, EncoderCapability, EncoderCaps, EncoderGateStatus,
    EncoderGates, GetCapabilitiesResult, LatencyRangeCaps, PixelPaths, PlatformCaps,
    PlatformConverter, PreviewAvailability, VideoSourceCap,
};

mod preview_encode;
pub use preview_encode::{PreviewEncodeFallback, PreviewEncodeMode};

mod reload_config;
pub use reload_config::{
    ReloadApplies, ReloadAudioConfig, ReloadBitrate, ReloadConfigParams, ReloadConfigResult,
    ReloadLive, ReloadSrt,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enums_serialize_to_wire_strings() {
        assert_eq!(
            serde_json::to_value(StreamState::Streaming).unwrap(),
            "streaming"
        );
        assert_eq!(serde_json::to_value(InputMode::Manual).unwrap(), "manual");
        assert_eq!(
            serde_json::to_value(BalancerAlgorithm::Aimd).unwrap(),
            "aimd"
        );
        assert_eq!(serde_json::to_value(MediaClass::Video).unwrap(), "video");
        assert_eq!(
            serde_json::to_value(PreviewTier::Webcodecs).unwrap(),
            "webcodecs"
        );
        assert_eq!(
            serde_json::to_value(EventTopic::SrtStats).unwrap(),
            "srt-stats"
        );
    }

    #[test]
    fn start_params_round_trip_with_balancer_default() {
        // Input WITHOUT balancer — serde fills the adaptive default (Zod parity).
        let p: StartParams = serde_json::from_value(json!({
            "pipeline": "h264_camlink_1080p",
            "srt": { "host": "relay.example.com", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
        }))
        .unwrap();
        assert_eq!(p.bitrate.balancer, BalancerAlgorithm::Adaptive);
        assert_eq!(p.srt.port, 8890);
        assert!(p.input_id.is_none());

        // Re-serialize: optionals omitted, balancer present.
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["bitrate"]["balancer"], "adaptive");
        assert!(v["srt"].get("streamid").is_none());
        assert!(v.get("input_id").is_none());
        assert!(p.codec.is_none());
        assert!(p.resolution.is_none());
        assert!(p.framerate.is_none());
        assert!(v.get("codec").is_none());
        assert!(v.get("resolution").is_none());
        assert!(v.get("framerate").is_none());
    }

    #[test]
    fn start_params_video_encode_fields_are_additive_and_round_trip() {
        let p: StartParams = serde_json::from_value(json!({
            "pipeline": "hdmi",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 },
            "codec": "h265",
            "resolution": "1920x1080",
            "framerate": 29.97
        }))
        .unwrap();
        assert_eq!(p.codec, Some(VideoCodec::H265));
        assert_eq!(p.resolution.as_deref(), Some("1920x1080"));
        assert_eq!(p.framerate, Some(29.97));

        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["codec"], "h265");
        assert_eq!(v["resolution"], "1920x1080");
        assert_eq!(v["framerate"], 29.97);
        let back: StartParams = serde_json::from_value(v).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn start_params_reject_unknown_codec() {
        let err = serde_json::from_value::<StartParams>(json!({
            "pipeline": "hdmi",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 },
            "codec": "vp9"
        }));
        assert!(err.is_err(), "an unknown codec is a typed parse reject");
    }

    #[test]
    fn capture_device_kind_is_additive_and_back_compat() {
        let legacy: CaptureDevice = serde_json::from_value(json!({
            "input_id": "video0",
            "device_path": "/dev/video0",
            "display_name": "USB Capture",
            "media_class": "video"
        }))
        .unwrap();
        assert!(legacy.kind.is_none());
        let reencoded = serde_json::to_string(&legacy).unwrap();
        assert!(
            !reencoded.contains("kind"),
            "absent kind must not serialize"
        );

        let typed: CaptureDevice = serde_json::from_value(json!({
            "input_id": "video0",
            "device_path": "/dev/video0",
            "display_name": "RØDE HDMI to USB-C",
            "media_class": "video",
            "kind": "uvc_h264"
        }))
        .unwrap();
        assert_eq!(typed.kind, Some(CaptureDeviceKind::UvcH264));
        let v = serde_json::to_value(&typed).unwrap();
        assert_eq!(v["kind"], "uvc_h264");
    }

    #[test]
    fn capture_device_naming_is_additive_and_back_compat() {
        // A legacy device carries none of the Todo-20 naming fields; they parse as
        // absent and MUST NOT re-serialize (byte-identical to a pre-Todo-20 wire).
        let legacy: CaptureDevice = serde_json::from_value(json!({
            "input_id": "audio0",
            "device_path": "hw:1,0",
            "display_name": "USB Audio",
            "media_class": "audio",
            "alsa_card_id": "Device"
        }))
        .unwrap();
        assert!(legacy.product_name.is_none());
        assert!(legacy.transport.is_none());
        assert!(legacy.stable_id.is_none());
        let reencoded = serde_json::to_string(&legacy).unwrap();
        for absent in ["product_name", "transport", "stable_id"] {
            assert!(
                !reencoded.contains(absent),
                "absent {absent} must not serialize"
            );
        }
        // Existing fields survive the round-trip unchanged.
        assert_eq!(legacy.display_name, "USB Audio");
        assert_eq!(legacy.alsa_card_id.as_deref(), Some("Device"));

        // A device carrying the new fields round-trips them.
        let named: CaptureDevice = serde_json::from_value(json!({
            "input_id": "audio0",
            "device_path": "hw:1,0",
            "display_name": "USB Audio",
            "media_class": "audio",
            "product_name": "NT-USB #1",
            "transport": "usb",
            "stable_id": "usb:19f7:0003:SN-A"
        }))
        .unwrap();
        assert_eq!(named.product_name.as_deref(), Some("NT-USB #1"));
        assert_eq!(named.transport, Some(DeviceTransport::Usb));
        assert_eq!(named.stable_id.as_deref(), Some("usb:19f7:0003:SN-A"));
        let v = serde_json::to_value(&named).unwrap();
        assert_eq!(v["product_name"], "NT-USB #1");
        assert_eq!(v["transport"], "usb");
        assert_eq!(v["stable_id"], "usb:19f7:0003:SN-A");
    }

    #[test]
    fn reload_config_audio_is_additive_and_back_compat() {
        let legacy: ReloadConfigParams =
            serde_json::from_value(json!({ "srt": { "latency_ms": 2000 } })).unwrap();
        assert!(legacy.audio.is_none());
        let v = serde_json::to_value(&legacy).unwrap();
        assert!(v.get("audio").is_none());

        let with_audio: ReloadConfigParams =
            serde_json::from_value(json!({ "audio": { "delay_ms": 120 } })).unwrap();
        assert_eq!(
            with_audio.audio.as_ref().unwrap().delay_ms,
            Some(120),
            "audio.delay_ms round-trips"
        );
        let back = serde_json::to_value(&with_audio).unwrap();
        assert_eq!(back["audio"]["delay_ms"], 120);
    }

    #[test]
    fn reload_audio_delay_ms_signed_is_additive_and_legacy_byte_identical() {
        for prior in [0_u32, 1, 120, 2000] {
            let legacy: ReloadAudioConfig =
                serde_json::from_value(json!({ "delay_ms": prior })).unwrap();
            assert_eq!(legacy.delay_ms, Some(prior));
            assert!(legacy.delay_ms_signed.is_none());
            let wire = serde_json::to_value(&legacy).unwrap();
            assert_eq!(wire, json!({ "delay_ms": prior }));
        }

        let signed: ReloadAudioConfig =
            serde_json::from_value(json!({ "delay_ms_signed": -1500 })).unwrap();
        assert_eq!(signed.delay_ms_signed, Some(-1500));
        assert!(signed.delay_ms.is_none());
        let wire = serde_json::to_value(&signed).unwrap();
        assert_eq!(wire, json!({ "delay_ms_signed": -1500 }));
    }

    /// The idle meter's device preference is a THREE-state field, and the three
    /// states must be distinguishable on the wire: an absent key leaves the
    /// engine's current preference alone (every legacy caller, and every reload
    /// that only carries a delay), an explicit `null` returns the meter to its own
    /// delivery-based auto-pick, and a string names the device to prefer.
    #[test]
    fn reload_audio_meter_device_distinguishes_absent_null_and_named() {
        let absent: ReloadAudioConfig = serde_json::from_value(json!({ "delay_ms": 120 })).unwrap();
        assert_eq!(
            absent.meter_device, None,
            "an absent key must mean `leave the preference unchanged`"
        );
        assert_eq!(
            serde_json::to_value(&absent).unwrap(),
            json!({ "delay_ms": 120 }),
            "a legacy reload stays byte-identical"
        );

        let auto: ReloadAudioConfig =
            serde_json::from_value(json!({ "meter_device": null })).unwrap();
        assert_eq!(
            auto.meter_device,
            Some(None),
            "an explicit null must mean `clear the preference` (Auto), NOT `unchanged`"
        );
        assert_eq!(
            serde_json::to_value(&auto).unwrap(),
            json!({ "meter_device": null }),
            "clearing round-trips as an explicit null"
        );

        let named: ReloadAudioConfig =
            serde_json::from_value(json!({ "meter_device": "hw:CARD=usbaudio" })).unwrap();
        assert_eq!(named.meter_device, Some(Some("hw:CARD=usbaudio".into())));
        assert_eq!(
            serde_json::to_value(&named).unwrap(),
            json!({ "meter_device": "hw:CARD=usbaudio" })
        );
    }

    #[test]
    fn reload_audio_both_delay_fields_parse_independently() {
        let both: ReloadAudioConfig =
            serde_json::from_value(json!({ "delay_ms": 500, "delay_ms_signed": -500 })).unwrap();
        assert_eq!(both.delay_ms, Some(500));
        assert_eq!(both.delay_ms_signed, Some(-500));
        let wire = serde_json::to_value(&both).unwrap();
        assert_eq!(wire["delay_ms"], 500);
        assert_eq!(wire["delay_ms_signed"], -500);
        let back: ReloadAudioConfig = serde_json::from_value(wire).unwrap();
        assert_eq!(back, both);
    }

    #[test]
    fn start_params_audio_section_is_additive_and_round_trips() {
        let bare: StartParams = serde_json::from_value(json!({
            "pipeline": "hdmi",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
        }))
        .unwrap();
        assert!(bare.audio.is_none());
        assert!(serde_json::to_value(&bare).unwrap().get("audio").is_none());

        for delay in [-2000_i32, 0, 2000] {
            let p: StartParams = serde_json::from_value(json!({
                "pipeline": "hdmi",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 },
                "audio": { "device": "hw:1,0", "codec": "aac", "delay_ms": delay }
            }))
            .unwrap();
            let audio = p.audio.as_ref().unwrap();
            assert_eq!(audio.device.as_deref(), Some("hw:1,0"));
            assert_eq!(audio.codec.as_deref(), Some("aac"));
            assert_eq!(audio.delay_ms, Some(delay));
            let back: StartParams =
                serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
            assert_eq!(back, p);
        }
    }

    #[test]
    fn audio_backend_override_is_additive_and_absence_stays_distinct() {
        let legacy: AudioConfig = serde_json::from_value(json!({ "device": "hw:1,0" })).unwrap();
        assert_eq!(
            legacy.backend, None,
            "absence delegates to persisted config"
        );
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("backend")
                .is_none(),
            "a legacy audio object stays byte-identical"
        );

        for (backend, wire) in [
            (AudioBackendWire::Alsa, "alsa"),
            (AudioBackendWire::Pipewire, "pipewire"),
        ] {
            let parsed: AudioConfig = serde_json::from_value(json!({ "backend": wire })).unwrap();
            assert_eq!(parsed.backend, Some(backend));
            assert_eq!(serde_json::to_value(parsed).unwrap()["backend"], wire);
        }
    }

    #[test]
    fn audio_delay_signed_clamps_to_bounds() {
        let max = crate::constants::AUDIO_DELAY_MAX_MS as i32;
        assert_eq!(clamp_audio_delay_ms_signed(0), 0);
        assert_eq!(clamp_audio_delay_ms_signed(1500), 1500);
        assert_eq!(clamp_audio_delay_ms_signed(-1500), -1500);
        assert_eq!(clamp_audio_delay_ms_signed(max), max);
        assert_eq!(clamp_audio_delay_ms_signed(-max), -max);
        assert_eq!(clamp_audio_delay_ms_signed(999_999), max);
        assert_eq!(clamp_audio_delay_ms_signed(-999_999), -max);
    }

    #[test]
    fn switch_input_mode_defaults_to_manual() {
        let p: SwitchInputParams = serde_json::from_value(json!({ "input_id": "video0" })).unwrap();
        assert_eq!(p.mode, InputMode::Manual);
    }

    #[test]
    fn preview_session_params_discriminate_on_action() {
        let start: PreviewSessionParams =
            serde_json::from_value(json!({ "action": "start", "tier": "webcodecs" })).unwrap();
        assert!(matches!(
            start,
            PreviewSessionParams::Start {
                tier: PreviewTier::Webcodecs
            }
        ));
        let v = serde_json::to_value(&start).unwrap();
        assert_eq!(v["action"], "start");
        assert_eq!(v["tier"], "webcodecs");

        let signal: PreviewSessionParams = serde_json::from_value(
            json!({ "action": "signal", "session_id": "s1", "sdp": "v=0..." }),
        )
        .unwrap();
        assert!(matches!(signal, PreviewSessionParams::Signal { .. }));
    }

    #[test]
    fn preview_transport_uds_binary_shape() {
        let r = PreviewSessionResult {
            session_id: "s1".into(),
            tier: PreviewTier::Webcodecs,
            transport: PreviewTransport::UdsBinary {
                socket: crate::constants::PREVIEW_SOCKET_PATH.into(),
            },
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["transport"]["kind"], "uds-binary");
        assert_eq!(v["transport"]["socket"], "/run/cerastream/preview.sock");
    }

    #[test]
    fn subscribe_events_topics_optional() {
        let p: SubscribeEventsParams = serde_json::from_value(json!({})).unwrap();
        assert!(p.topics.is_none());
        let p2: SubscribeEventsParams =
            serde_json::from_value(json!({ "topics": ["status", "error"] })).unwrap();
        assert_eq!(
            p2.topics.unwrap(),
            vec![EventTopic::Status, EventTopic::Error]
        );
    }

    #[test]
    fn get_capabilities_result_serializes_tiers() {
        let r = GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "3840x2160".into(),
                hardware_kind: None,
                source: None,
                converter: None,
            },
            encoder: EncoderCaps {
                default_codec: None,
                codecs: vec!["h265".into(), "h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500_000,
                    max: 20_000_000,
                    unit: "bps".into(),
                },
            },
            encoders: vec![],
            sources: vec![
                VideoSourceCap {
                    id: "hdmi".into(),
                    supports_audio: true,
                    supports_resolution_override: true,
                    supports_framerate_override: true,
                    default_resolution: "1080p".into(),
                    default_framerate: 30,
                },
                VideoSourceCap {
                    id: "usb_mjpeg".into(),
                    supports_audio: false,
                    supports_resolution_override: true,
                    supports_framerate_override: false,
                    default_resolution: "720p".into(),
                    default_framerate: 30,
                },
            ],
            audio_live_switch: Some(true),
            audio_backends: Some(AudioBackendsCaps {
                supported: vec![AudioBackendWire::Alsa, AudioBackendWire::Pipewire],
                active: AudioBackendWire::Pipewire,
            }),
            latency_range: Some(LatencyRangeCaps {
                min: 100,
                default: 1500,
                max: 5000,
            }),
            fec_capable: Some(true),
            supported_profiles: Some(vec![
                "balanced".into(),
                "low-latency".into(),
                "resilient".into(),
                "classic".into(),
                "low-latency-fec".into(),
            ]),
            profile_catalog_version: Some("1.0.0".into()),
            preview: None,
            network_embedded_audio: Some(true),
            features: Some(vec!["video-passthrough".into()]),
            pixel_paths: Some(PixelPaths::SiliconOnly),
        };

        let v = serde_json::to_value(&r).unwrap();

        assert!(v["platform"].is_object());
        assert!(v["encoder"].is_object());
        assert!(v["sources"].is_array());

        assert_eq!(v["latency_range"]["min"], 100);
        assert_eq!(v["latency_range"]["default"], 1500);
        assert_eq!(v["latency_range"]["max"], 5000);

        assert_eq!(v["fec_capable"], true);

        assert_eq!(v["supported_profiles"][0], "balanced");
        assert_eq!(v["supported_profiles"][4], "low-latency-fec");
        assert_eq!(v["profile_catalog_version"], "1.0.0");

        assert_eq!(v["platform"]["supports_h265"], true);
        assert_eq!(v["platform"]["hardware_accelerated"], true);
        assert_eq!(v["platform"]["max_resolution"], "3840x2160");

        assert_eq!(v["encoder"]["codecs"], json!(["h265", "h264"]));
        assert_eq!(v["encoder"]["bitrate_range"]["min"], 500_000);
        assert_eq!(v["encoder"]["bitrate_range"]["max"], 20_000_000);
        assert_eq!(v["encoder"]["bitrate_range"]["unit"], "bps");

        assert_eq!(v["sources"][0]["id"], "hdmi");
        assert_eq!(v["sources"][0]["supports_audio"], true);
        assert_eq!(v["sources"][0]["default_framerate"], 30);
        assert_eq!(v["sources"][1]["id"], "usb_mjpeg");
        assert_eq!(v["sources"][1]["supports_audio"], false);
        assert_eq!(v["sources"][1]["supports_framerate_override"], false);

        assert_eq!(v["network_embedded_audio"], true);
        assert_eq!(
            v["audio_backends"]["supported"],
            json!(["alsa", "pipewire"])
        );
        assert_eq!(v["audio_backends"]["active"], "pipewire");

        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn get_capabilities_result_has_no_tier2_or_tier4() {
        let r = GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: false,
                hardware_accelerated: false,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
                converter: None,
            },
            encoder: EncoderCaps {
                default_codec: None,
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            encoders: vec![],
            sources: vec![VideoSourceCap {
                id: "test".into(),
                supports_audio: false,
                supports_resolution_override: false,
                supports_framerate_override: false,
                default_resolution: "1080p".into(),
                default_framerate: 30,
            }],
            audio_live_switch: Some(true),
            audio_backends: None,
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: None,
            features: None,
            pixel_paths: None,
        };

        let v = serde_json::to_value(&r).unwrap();
        let top = v.as_object().unwrap();

        let mut keys: Vec<&str> = top.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["audio_live_switch", "encoder", "platform", "sources"]
        );

        assert!(top.get("devices").is_none());
        assert!(v["platform"].get("caps").is_none());
        assert!(v["sources"][0].get("caps").is_none());

        assert!(top.get("deps").is_none());
        assert!(top.get("conflicts").is_none());
        assert!(top.get("compatible_hardware").is_none());
        assert!(v["encoder"].get("compatible_hardware").is_none());
    }

    #[test]
    fn get_capabilities_audio_live_switch_is_additive() {
        let r = GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
                converter: None,
            },
            encoder: EncoderCaps {
                default_codec: None,
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            encoders: vec![],
            sources: vec![],
            audio_live_switch: Some(true),
            audio_backends: None,
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: None,
            features: None,
            pixel_paths: None,
        };

        let wire = serde_json::to_string(&r).unwrap();
        let back: GetCapabilitiesResult = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            back.audio_live_switch,
            Some(true),
            "audio_live_switch round-trips"
        );

        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["audio_live_switch"], true);
    }

    #[test]
    fn get_capabilities_audio_live_switch_legacy_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.audio_live_switch, None,
            "legacy result without audio_live_switch deserializes with None"
        );

        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("audio_live_switch"),
            "None must not serialize (skip_serializing_if)"
        );
    }

    #[test]
    fn get_capabilities_network_embedded_audio_is_additive() {
        let r = GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
                converter: None,
            },
            encoder: EncoderCaps {
                default_codec: None,
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            encoders: vec![],
            sources: vec![],
            audio_live_switch: Some(true),
            audio_backends: None,
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: Some(true),
            features: None,
            pixel_paths: None,
        };

        let wire = serde_json::to_string(&r).unwrap();
        let back: GetCapabilitiesResult = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            back.network_embedded_audio,
            Some(true),
            "network_embedded_audio round-trips"
        );

        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["network_embedded_audio"], true);
    }

    #[test]
    fn get_capabilities_network_embedded_audio_legacy_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.network_embedded_audio, None,
            "legacy result without network_embedded_audio deserializes with None"
        );

        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("network_embedded_audio"),
            "None must not serialize (skip_serializing_if)"
        );
    }

    #[test]
    fn get_capabilities_features_is_additive_and_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.features, None,
            "legacy result without features deserializes with None"
        );
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("features"),
            "None must not serialize (skip_serializing_if)"
        );

        let mut r = decoded;
        assert_eq!(r.prepare_handle, None);
        assert!(!reencoded.contains("prepare_handle"));
        r.features = Some(vec!["video-passthrough".into()]);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["features"][0], "video-passthrough");
        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, r, "features round-trips");
    }

    #[test]
    fn start_params_video_passthrough_is_additive_and_round_trips() {
        let legacy: StartParams = serde_json::from_value(json!({
            "pipeline": "libuvch264",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
        }))
        .unwrap();
        assert_eq!(
            legacy.video_passthrough, None,
            "absent ⇒ None (engine treats as auto)"
        );
        let v = serde_json::to_value(&legacy).unwrap();
        assert!(
            v.get("video_passthrough").is_none(),
            "absent video_passthrough must not serialize"
        );

        for (variant, wire) in [
            (VideoPassthrough::Auto, "auto"),
            (VideoPassthrough::Force, "force"),
            (VideoPassthrough::Off, "off"),
            (VideoPassthrough::On, "on"),
        ] {
            let mut p = legacy.clone();
            p.video_passthrough = Some(variant);
            let v = serde_json::to_value(&p).unwrap();
            assert_eq!(v["video_passthrough"], wire);
            let back: StartParams = serde_json::from_value(v).unwrap();
            assert_eq!(back, p);
        }
    }

    #[test]
    fn start_params_composition_is_additive_and_uses_element_layout_nicks() {
        let legacy: StartParams = serde_json::from_value(json!({
            "pipeline": "hdmi",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
        }))
        .unwrap();
        assert!(legacy.composition.is_none());
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("composition")
                .is_none(),
            "a legacy start must stay byte-identical"
        );

        let composed: StartParams = serde_json::from_value(json!({
            "pipeline": "hdmi",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 },
            "composition": {
                "secondary_input_id": "/dev/video1",
                "layout": "pbp-top-bottom",
                "alpha": 0.5
            }
        }))
        .unwrap();
        let composition = composed.composition.as_ref().unwrap();
        assert_eq!(composition.layout, CompositionLayout::PbpTopBottom);
        assert_eq!(composition.layout.as_str(), "pbp-top-bottom");
        assert_eq!(composition.alpha, Some(0.5));
        assert_eq!(
            serde_json::from_value::<StartParams>(serde_json::to_value(&composed).unwrap())
                .unwrap(),
            composed
        );
    }

    #[test]
    fn audio_mode_is_additive_and_lowercase_wire() {
        let legacy: AudioConfig = serde_json::from_value(serde_json::json!({
            "device": "usbaudio"
        }))
        .unwrap();
        assert_eq!(legacy.mode, None, "absent mode ⇒ None (legacy inference)");
        let v = serde_json::to_value(&legacy).unwrap();
        assert!(
            v.get("mode").is_none(),
            "absent mode must not serialize (backward compatible wire)"
        );

        for (variant, wire) in [
            (AudioMode::None, "none"),
            (AudioMode::Default, "default"),
            (AudioMode::Device, "device"),
        ] {
            let mut a = legacy.clone();
            a.mode = Some(variant);
            let v = serde_json::to_value(&a).unwrap();
            assert_eq!(v["mode"], wire);
            let back: AudioConfig = serde_json::from_value(v).unwrap();
            assert_eq!(back, a);
        }
    }

    #[test]
    fn set_bitrate_result_passthrough_fields_are_additive() {
        let applied = SetBitrateResult {
            applied: AppliedBitrate { max_bitrate: 6000 },
            bitrate_control: None,
            reason: None,
        };
        let v = serde_json::to_value(&applied).unwrap();
        assert!(v.get("bitrate_control").is_none());
        assert!(v.get("reason").is_none());

        let no_op = SetBitrateResult {
            applied: AppliedBitrate { max_bitrate: 6000 },
            bitrate_control: Some(BitrateControl::SourceFixed),
            reason: Some("passthrough".into()),
        };
        let v = serde_json::to_value(&no_op).unwrap();
        assert_eq!(v["bitrate_control"], "source-fixed");
        assert_eq!(v["reason"], "passthrough");
        let back: SetBitrateResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, no_op);
    }

    #[test]
    fn platform_caps_hardware_kind_source_and_converter_round_trip() {
        let caps = PlatformCaps {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: "1920x1080".into(),
            hardware_kind: Some("rk3588".into()),
            source: Some("detected".into()),
            converter: Some(PlatformConverter::Librga),
        };
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["hardware_kind"], "rk3588");
        assert_eq!(v["source"], "detected");
        assert_eq!(v["converter"], "librga");
        let back: PlatformCaps = serde_json::from_value(v).unwrap();
        assert_eq!(back, caps);
    }

    #[test]
    fn platform_caps_hardware_kind_legacy_back_compat() {
        let legacy =
            r#"{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"}"#;
        let decoded: PlatformCaps = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.hardware_kind, None);
        assert_eq!(decoded.source, None);
        assert_eq!(decoded.converter, None);
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("hardware_kind") && !reencoded.contains("source"),
            "absent additive fields must not serialize (skip_serializing_if)"
        );
    }

    #[test]
    fn get_capabilities_latency_range_is_additive_and_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.latency_range, None,
            "legacy result without latency_range deserializes with None"
        );
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("latency_range"),
            "absent latency_range must not serialize"
        );

        let range = LatencyRangeCaps {
            min: 100,
            default: 1500,
            max: 5000,
        };
        let wire = serde_json::to_value(&range).unwrap();
        assert_eq!(wire, json!({ "min": 100, "default": 1500, "max": 5000 }));
        let back: LatencyRangeCaps = serde_json::from_value(wire).unwrap();
        assert_eq!(back, range, "latency_range round-trips");
    }

    #[test]
    fn srt_config_latency_max_ms_is_additive() {
        // Legacy callers omit latency_max_ms entirely; it must still deserialize.
        let legacy: SrtConfig =
            serde_json::from_value(json!({ "host": "relay", "port": 8890, "latency_ms": 2000 }))
                .unwrap();
        assert_eq!(legacy.latency_max_ms, None);
        let reencoded = serde_json::to_string(&legacy).unwrap();
        assert!(
            !reencoded.contains("latency_max_ms"),
            "absent latency_max_ms must not serialize"
        );

        let capped: SrtConfig = serde_json::from_value(
            json!({ "host": "relay", "port": 8890, "latency_ms": 2000, "latency_max_ms": 3500 }),
        )
        .unwrap();
        assert_eq!(
            capped.latency_max_ms,
            Some(3500),
            "latency_max_ms round-trips"
        );
        let v = serde_json::to_value(&capped).unwrap();
        assert_eq!(v["latency_max_ms"], 3500);
    }

    #[test]
    fn srt_config_fec_is_additive_and_back_compat() {
        // Legacy callers omit fec + receiver_supports_fec; both must default to
        // off and stay off the wire (byte-identical to a pre-FEC caller).
        let legacy: SrtConfig =
            serde_json::from_value(json!({ "host": "relay", "port": 8890, "latency_ms": 2000 }))
                .unwrap();
        assert_eq!(legacy.fec, None);
        assert!(!legacy.receiver_supports_fec);
        let reencoded = serde_json::to_string(&legacy).unwrap();
        assert!(
            !reencoded.contains("fec"),
            "absent fec/receiver_supports_fec must not serialize"
        );

        let with_fec: SrtConfig = serde_json::from_value(json!({
            "host": "relay",
            "port": 8890,
            "latency_ms": 2000,
            "fec": "fec,layout:staircase,rows:10,cols:10,arq:onreq",
            "receiver_supports_fec": true,
        }))
        .unwrap();
        assert_eq!(
            with_fec.fec.as_deref(),
            Some("fec,layout:staircase,rows:10,cols:10,arq:onreq")
        );
        assert!(with_fec.receiver_supports_fec);
        let v = serde_json::to_value(&with_fec).unwrap();
        assert_eq!(v["fec"], "fec,layout:staircase,rows:10,cols:10,arq:onreq");
        assert_eq!(v["receiver_supports_fec"], true);
    }

    #[test]
    fn get_capabilities_fec_capable_is_additive_and_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.fec_capable, None,
            "legacy result without fec_capable deserializes with None"
        );
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("fec_capable"),
            "absent fec_capable must not serialize"
        );

        let mut caps = decoded;
        caps.fec_capable = Some(true);
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["fec_capable"], true);
        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back.fec_capable, Some(true), "fec_capable round-trips");
    }

    #[test]
    fn get_capabilities_preview_is_additive_and_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.preview, None,
            "legacy result without preview deserializes with None"
        );
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("preview"),
            "absent preview must not serialize"
        );

        let mut caps = decoded;
        caps.preview = Some(PreviewAvailability {
            enabled: true,
            port: Some(9997),
            bound: true,
            preview_hw_capability: Some(true),
        });
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["preview"]["enabled"], true);
        assert_eq!(v["preview"]["port"], 9997);
        assert_eq!(v["preview"]["bound"], true);
        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back.preview, caps.preview, "preview round-trips");
    }

    #[test]
    fn preview_availability_port_omits_when_absent() {
        let unbound = PreviewAvailability {
            enabled: true,
            port: None,
            bound: false,
            preview_hw_capability: None,
        };
        let v = serde_json::to_value(&unbound).unwrap();
        assert_eq!(v["enabled"], true);
        assert_eq!(v["bound"], false);
        assert!(v.get("port").is_none(), "absent port must not serialize");
        let back: PreviewAvailability = serde_json::from_value(v).unwrap();
        assert_eq!(back, unbound);
    }

    /// An UNKNOWN capability (a legacy engine) and a DENIED one (`false`) must
    /// stay apart on the wire: collapsing them either hides a toggle the board
    /// supports or offers one it cannot honour.
    #[test]
    fn preview_hw_capability_is_additive_and_unknown_is_not_denied() {
        let legacy: PreviewAvailability =
            serde_json::from_value(json!({ "enabled": true, "bound": true })).unwrap();
        assert_eq!(legacy.preview_hw_capability, None);
        let reencoded = serde_json::to_string(&legacy).unwrap();
        assert!(
            !reencoded.contains("preview_hw_capability"),
            "an unknown capability must not serialize as a denied one"
        );

        for capability in [false, true] {
            let stated = PreviewAvailability {
                preview_hw_capability: Some(capability),
                ..legacy.clone()
            };
            let v = serde_json::to_value(&stated).unwrap();
            assert_eq!(v["preview_hw_capability"], capability);
            let back: PreviewAvailability = serde_json::from_value(v).unwrap();
            assert_eq!(back, stated);
        }
    }

    #[test]
    fn get_capabilities_profiles_are_additive_and_back_compat() {
        let legacy = r#"{"platform":{"supports_h265":true,"hardware_accelerated":true,"max_resolution":"1920x1080"},"encoder":{"codecs":["h264"],"bitrate_range":{"min":500,"max":6000,"unit":"kbps"}},"sources":[]}"#;
        let decoded: GetCapabilitiesResult = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.supported_profiles, None);
        assert_eq!(decoded.profile_catalog_version, None);
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(
            !reencoded.contains("supported_profiles"),
            "absent supported_profiles must not serialize"
        );
        assert!(
            !reencoded.contains("profile_catalog_version"),
            "absent profile_catalog_version must not serialize"
        );

        let mut caps = decoded;
        caps.supported_profiles = Some(vec![
            "balanced".into(),
            "low-latency".into(),
            "resilient".into(),
            "classic".into(),
            "low-latency-fec".into(),
        ]);
        caps.profile_catalog_version = Some("1.0.0".into());
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["supported_profiles"][0], "balanced");
        assert_eq!(v["supported_profiles"][4], "low-latency-fec");
        assert_eq!(v["profile_catalog_version"], "1.0.0");
        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, caps, "profile fields round-trip");
    }
}
