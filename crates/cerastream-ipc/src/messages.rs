//! The eight v1 control methods + the `hello` handshake (schema.md "v1 messages").
//!
//! Each `serde` type mirrors a Zod schema in `bindings/typescript/src/messages.ts`
//! / `types.ts` byte-for-byte: the JSON shape on the wire is the contract. Field
//! names are domain-level snake_case (never engine internals).

use serde::{Deserialize, Serialize};

pub use crate::device_class::{CaptureDeviceKind, DeviceTransport};

/// `skip_serializing_if` predicate for a `bool` that defaults `false`: keeps an
/// additive flag off the wire (legacy-byte-identical) unless it is `true`.
fn is_false(b: &bool) -> bool {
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
/// - `auto` (default): passthrough ONLY when the session is not under adaptive
///   bonded bitrate control (a fixed-bitrate session) AND every eligibility gate
///   holds; with adaptive bitrate active (the product norm) `auto` resolves to
///   transcode — codec-matched capture still applies, so the transcode is
///   same-codec decode→encode, never cross-codec.
/// - `force`: passthrough whenever eligibility holds, regardless of the adaptive
///   mode; if eligibility fails, `start` FAILS TYPED (never a silent transcode).
/// - `off`: always transcode (the legacy graph); the GOP preflight is not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoPassthrough {
    /// Passthrough only when adaptive bitrate is inactive and eligibility holds.
    #[default]
    Auto,
    /// Passthrough whenever eligibility holds; typed start failure otherwise.
    Force,
    /// Always transcode (never passthrough).
    Off,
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
    /// Device/LAN tier: encoded access units over the binary preview socket.
    Webcodecs,
    /// Remote tier: WebRTC media path (attach-on-demand).
    Webrtc,
}

// ---- hello handshake (mandatory first call) ----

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
    /// `@ceralive/cerastream` semver (schema source of truth).
    pub schema_version: String,
    /// cerastream CalVer build string.
    pub engine_version: String,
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

/// Audio config section of the unified engine config (`audioConfigSchema`).
/// Additive (0.4.0): every field is optional, so a legacy caller omits the whole
/// `audio` section and a 0.3.0 engine ignores it. `delay_ms` is the A/V-sync
/// delay in milliseconds, signed from birth — positive shifts audio later,
/// negative earlier — and is clamped to `±AUDIO_DELAY_MAX_MS`
/// ([`clamp_audio_delay_ms_signed`]) when applied.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AudioConfig {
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
    /// Additive (0.5.0): same-codec passthrough policy (auto / force / off);
    /// absent ⇒ [`VideoPassthrough::Auto`]. An engine that predates the feature
    /// ignores it and always transcodes (fail-closed feature negotiation lives in
    /// CeraUI, gated on `get-capabilities.features`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_passthrough: Option<VideoPassthrough>,
}

/// `start` result (`startResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartResult {
    /// Id of the started stream session.
    pub session_id: String,
    /// Stream state after `start` (`starting` or `streaming`).
    pub state: StreamState,
}

// ---- 2. stop ----

/// `stop` params (`stopParamsSchema`, optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StopParams {
    /// Optional human-readable reason recorded for the stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `stop` result (`stopResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopResult {
    /// Stream state after `stop` (`idle`).
    pub state: StreamState,
}

// ---- 3. reload-config (replaces SIGHUP) ----

/// Bitrate fields of `reload-config` (all optional — post-clamp partial update).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadBitrate {
    /// New lower bound (kbps); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bitrate: Option<u32>,
    /// New upper bound (kbps); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bitrate: Option<u32>,
    /// New balancer algorithm; unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancer: Option<BalancerAlgorithm>,
}

/// SRT fields of `reload-config` (all optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadSrt {
    /// New SRT receive latency (ms); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
}

/// Audio fields of `reload-config` (all optional; Phase 1.5, additive). `delay_ms`
/// is the A/V-sync delay applied to the `Role::AudioDelay` element, clamped to
/// [`crate::constants::AUDIO_DELAY_MAX_MS`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadAudioConfig {
    /// A/V-sync delay in milliseconds, clamped to
    /// [`crate::constants::AUDIO_DELAY_MAX_MS`]; unchanged when absent. The legacy
    /// unsigned field — NEVER retyped (a 0.3.0 caller keeps sending it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
    /// Additive (0.4.0): the signed A/V-sync delay sibling of [`Self::delay_ms`]
    /// (clamped to `±AUDIO_DELAY_MAX_MS`, negative = audio earlier). A 0.4.0
    /// engine prefers this when present, else the legacy unsigned `delay_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms_signed: Option<i32>,
}

/// `reload-config` params (`reloadConfigParamsSchema`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadConfigParams {
    /// Bitrate fields to update; absent leaves them unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<ReloadBitrate>,
    /// SRT fields to update; absent leaves them unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srt: Option<ReloadSrt>,
    /// Additive (Phase 1.5): live audio A/V-sync delay. Absent on legacy callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<ReloadAudioConfig>,
}

/// `reload-config` result (`reloadConfigResultSchema`) — the post-clamp values
/// actually applied (same shape as the params).
///
/// Additive (0.5.0): when the reload carries a bitrate change but a PASSTHROUGH
/// graph is active, the bitrate is NOT applied — `bitrate_control` = `source-fixed`
/// with `reason` = `"passthrough"` report that (the non-bitrate fields, e.g. audio
/// delay, still apply and `applied` echoes them). Absent on a transcode reload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadConfigResult {
    /// The post-clamp values actually applied.
    pub applied: ReloadConfigParams,
    /// Additive (0.5.0): bitrate ownership when the reload carried a bitrate change;
    /// absent when no bitrate change was requested or on legacy emitters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_control: Option<BitrateControl>,
    /// Additive (0.5.0): machine-stable non-applied reason (`"passthrough"`) when a
    /// bitrate change could not be applied; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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

// ---- 5b. switch-audio (additive; the audio mirror of switch-input) ----

/// `switch-audio` params (`switchAudioParamsSchema`). The audio analogue of
/// [`SwitchInputParams`]: it drives the live audio `fallbackswitch` `active-pad`
/// (the Task-17 `AudioSwitchGraph`), never the video switch. `mode` is optional
/// (absent ⇒ manual); an unknown `audio_input_id` is rejected with the audio-
/// specific not-found error, never the video `device.not_found`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchAudioParams {
    /// Audio device/input identifier from `list-devices`.
    pub audio_input_id: String,
    /// Switch mode; absent ⇒ manual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<InputMode>,
}

/// `switch-audio` result (`switchAudioResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchAudioResult {
    /// The audio input id now active.
    pub active_audio_input: String,
    /// The mode now in effect.
    pub mode: InputMode,
}

// ---- 6. list-devices ----

/// A capture-format capability (`captureCapSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureCap {
    /// Capture width in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Capture height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// e.g. `"30/1"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<String>,
    /// GStreamer media type the format carries, e.g. `"video/x-h265"`.
    /// Additive (v1); absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

/// A capture device (`captureDeviceSchema`) — used by `list-devices` + `device` events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureDevice {
    /// Stable id used by `switch-input`.
    pub input_id: String,
    /// e.g. `/dev/video0` (the de-dup key).
    pub device_path: String,
    /// Human-readable device label.
    pub display_name: String,
    /// Whether this is a video or audio device.
    pub media_class: MediaClass,
    /// Supported capture formats, when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<Vec<CaptureCap>>,
    /// Additive (0.4.0): the engine's typed device family; absent on a legacy
    /// producer (CeraUI then falls back to a name/bus heuristic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CaptureDeviceKind>,
    /// Additive: ALSA card id for `media_class: audio` devices ONLY, from the
    /// GStreamer props `alsa.id` / `alsa.card_name` / `api.alsa.card.name` (first
    /// non-empty wins). Absent on video devices and on legacy producers. Distinct
    /// from `display_name` (which is GStreamer's generic `device.display_name()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alsa_card_id: Option<String>,
    /// Additive (Todo 20): the real product name, de-duplicated with a `#N` suffix
    /// when another enumerated device shares it (`sources::naming`). `None` when no
    /// name better than the generic `display_name` is available — the consumer then
    /// keeps `display_name` as the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// Additive (Todo 20): how the device is physically attached. Absent on a
    /// legacy producer or when no hint identifies a transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<DeviceTransport>,
    /// Additive (Todo 20): a reboot-stable hardware identity (`vendor:product` +
    /// serial, or the physical USB port), independent of the reorder-fragile
    /// `input_id` / `device_path`. Absent on a legacy producer or when the device
    /// exposes no persistent attribute to key on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_id: Option<String>,
}

/// `list-devices` params (`listDevicesParamsSchema`, optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ListDevicesParams {
    /// Filter to a single media class; absent ⇒ all devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_class: Option<MediaClass>,
}

/// `list-devices` result (`listDevicesResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListDevicesResult {
    /// The discovered capture devices.
    pub devices: Vec<CaptureDevice>,
}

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
    /// frame. A legacy subscriber that omits it simply never receives it.
    AudioLevel,
}

impl EventTopic {
    /// All eight topics, in schema.md order (the default subscription set). The
    /// eighth (`AudioLevel`) is additive (Todo 21); it appends after the original
    /// seven so the existing order and every prior index is preserved.
    pub const ALL: [Self; 8] = [
        Self::Status,
        Self::Switch,
        Self::Device,
        Self::Bitrate,
        Self::SrtStats,
        Self::Error,
        Self::Preview,
        Self::AudioLevel,
    ];
}

/// `subscribe-events` params (`subscribeEventsParamsSchema`). Absent `topics`
/// means "all topics".
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SubscribeEventsParams {
    /// Topics to subscribe to; absent ⇒ all topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<EventTopic>>,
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
    /// Length-prefixed binary frames on the preview UDS (WebCodecs tier).
    UdsBinary {
        /// Always the preview socket path (`/run/cerastream/preview.sock`).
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

// ---- 8. get-capabilities ----

/// Tier-1 platform capability flags (`platformCapsSchema`). Mirrors HAL's
/// `cerastream-hal::Capabilities` as plain wire data; `max_resolution` is the
/// `"<width>x<height>"` label (e.g. `"1920x1080"`), never a structured pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformCaps {
    /// Whether the platform can encode H.265.
    pub supports_h265: bool,
    /// Whether encoding is hardware-accelerated on this platform.
    pub hardware_accelerated: bool,
    /// e.g. `"1920x1080"`.
    pub max_resolution: String,
    /// Additive: the resolved [`cerastream_hal::HardwareKind`] token the engine
    /// selected — `"rk3588" | "jetson" | "n100" | "generic"`. Absent on a legacy
    /// producer that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_kind: Option<String>,
    /// Additive: how `hardware_kind` was resolved — `"detected"` (auto-detection)
    /// or `"override"` (an explicit `[platform].hardware` config pin). Absent on a
    /// legacy producer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Tier-3 bitrate range (`bitrateRangeCapsSchema`). `unit` is the wire string
/// for HAL's `BitrateUnit` — `"bps"` (BitsPerSecond) or `"kbps"`
/// (KilobitsPerSecond).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BitrateRangeCaps {
    /// Minimum supported bitrate, in `unit`.
    pub min: u32,
    /// Maximum supported bitrate, in `unit`.
    pub max: u32,
    /// e.g. `"kbps"` or `"bps"`.
    pub unit: String,
}

/// SRT receive-latency capability range (`latencyRangeCapsSchema`), in
/// milliseconds. A CONTINUOUS control (not discrete buckets): CeraUI renders it
/// as a slider with these bounds and default. `max` is the device-recommended
/// ceiling; a receiver may advertise a lower cap that clamps the applied value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyRangeCaps {
    /// Minimum selectable latency (ms).
    pub min: u32,
    /// Default latency (ms) — the slider's initial value.
    pub default: u32,
    /// Maximum recommended latency (ms).
    pub max: u32,
}

/// Tier-3 encoder capabilities (`encoderCapsSchema`). `codecs` carries the codec
/// id strings (e.g. `"h264"`, `"h265"`) the platform can encode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncoderCaps {
    /// Codec id strings the platform can encode (e.g. `"h264"`, `"h265"`).
    pub codecs: Vec<String>,
    /// The encoder's supported bitrate range.
    pub bitrate_range: BitrateRangeCaps,
}

/// One supported video source in VideoSource-id string space
/// (`videoSourceCapSchema`). Mirrors HAL's `VideoSourceDescriptor` — `id` is the
/// persisted CeraUI pipeline id (e.g. `usb_mjpeg`, `hdmi`, `libuvch264`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoSourceCap {
    /// Persisted CeraUI pipeline id (e.g. `usb_mjpeg`, `hdmi`, `libuvch264`).
    pub id: String,
    /// Whether this source carries an audio leg.
    pub supports_audio: bool,
    /// Whether the capture resolution can be overridden.
    pub supports_resolution_override: bool,
    /// Whether the capture framerate can be overridden.
    pub supports_framerate_override: bool,
    /// Default capture resolution label (e.g. `"1080p"`).
    pub default_resolution: String,
    /// Default capture framerate in whole fps (e.g. `30`).
    pub default_framerate: u32,
}

/// Preview-server availability (`previewAvailabilitySchema`), reported on
/// `get-capabilities` as `preview`. Additive (0.4.0): lets the UI distinguish
/// "engine up but preview unbound / port-conflicted" (`enabled:true, bound:false`)
/// from "engine down" (no capabilities at all) so it renders "preview
/// unavailable" instead of dialing forever. `port` is present when a listener is
/// (or would be) bound. Absent on a legacy producer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewAvailability {
    /// Whether the preview server is enabled by config.
    pub enabled: bool,
    /// The preview server port, when a listener is (or would be) bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Whether the preview server actually bound its listener.
    pub bound: bool,
}

/// `get-capabilities` result (`getCapabilitiesResultSchema`) — the single source
/// of truth for the capability contract. Three tiers only: Tier-1 `platform`,
/// Tier-3 `encoder`, and the supported `sources`. Tier-2 per-device caps stay in
/// `list-devices`; Tier-4 add-on compatibility stays CeraUI-internal. Neither is
/// ever embedded here.
///
/// Additive (Phase 1.5): `audio_live_switch` flag indicates the engine supports
/// live audio switching (Task 20). Absent on legacy producers.
///
/// Additive (srt-receive-profiles): `supported_profiles` lists the SRT receive
/// presets this engine offers and `profile_catalog_version` versions that list, so
/// CeraUI can gate which presets it shows and detect a catalog it does not know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetCapabilitiesResult {
    /// Tier-1 platform-level capabilities.
    pub platform: PlatformCaps,
    /// Tier-3 encoder capabilities.
    pub encoder: EncoderCaps,
    /// Supported video sources in VideoSource-id string space.
    pub sources: Vec<VideoSourceCap>,
    /// Additive (Phase 1.5): true if the engine supports live audio switching.
    /// Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_live_switch: Option<bool>,
    /// Additive: SRT receive-latency range for the device-side latency control.
    /// Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_range: Option<LatencyRangeCaps>,
    /// Additive: whether this engine can encode FEC on the egress SRT socket
    /// (`SRTO_PACKETFILTER`). `Some(false)` ⇒ FEC understood but not yet offered;
    /// `Some(true)` ⇒ FEC encode available; `None` ⇒ legacy producer (unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fec_capable: Option<bool>,
    /// Additive: the SRT receive profiles this engine offers, as preset id strings
    /// (the v1 catalog: `balanced`, `low-latency`, `resilient`, `classic`,
    /// `low-latency-fec`). Absent on legacy producers (treat as "unknown — offer
    /// none").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_profiles: Option<Vec<String>>,
    /// Additive: semver of the profile catalog [`Self::supported_profiles`] comes
    /// from. Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_catalog_version: Option<String>,
    /// Additive (0.4.0): preview-server availability (enabled / port / bound), so
    /// the UI can tell an unbound/port-conflicted preview from a down engine.
    /// Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewAvailability>,
    /// Additive: `Some(true)` when the engine routes a network ingest source's
    /// embedded audio into the program mux while no `audio.device` is configured.
    /// Absent on legacy producers (treat as unsupported — today's ALSA/test-tone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_embedded_audio: Option<bool>,
    /// Additive (0.5.0): the named engine features the caller can rely on, e.g.
    /// `"video-passthrough"`. CeraUI reads this to fail-closed against an older
    /// engine — a new out-of-schema field is sent ONLY when its feature is listed,
    /// so an engine that predates the feature (and silently ignores the field)
    /// never applies a semantic the caller assumed. Absent on legacy producers ⇒
    /// treat as "no new features" and keep the exact legacy payload behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
}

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
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "3840x2160".into(),
                hardware_kind: None,
                source: None,
            },
            encoder: EncoderCaps {
                codecs: vec!["h265".into(), "h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500_000,
                    max: 20_000_000,
                    unit: "bps".into(),
                },
            },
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

        let back: GetCapabilitiesResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn get_capabilities_result_has_no_tier2_or_tier4() {
        let r = GetCapabilitiesResult {
            platform: PlatformCaps {
                supports_h265: false,
                hardware_accelerated: false,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
            },
            encoder: EncoderCaps {
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            sources: vec![VideoSourceCap {
                id: "test".into(),
                supports_audio: false,
                supports_resolution_override: false,
                supports_framerate_override: false,
                default_resolution: "1080p".into(),
                default_framerate: 30,
            }],
            audio_live_switch: Some(true),
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: None,
            features: None,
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
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
            },
            encoder: EncoderCaps {
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            sources: vec![],
            audio_live_switch: Some(true),
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: None,
            features: None,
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
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
            },
            encoder: EncoderCaps {
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            sources: vec![],
            audio_live_switch: Some(true),
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: Some(true),
            features: None,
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
    fn platform_caps_hardware_kind_and_source_round_trip() {
        let caps = PlatformCaps {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: "1920x1080".into(),
            hardware_kind: Some("rk3588".into()),
            source: Some("detected".into()),
        };
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["hardware_kind"], "rk3588");
        assert_eq!(v["source"], "detected");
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
        };
        let v = serde_json::to_value(&unbound).unwrap();
        assert_eq!(v["enabled"], true);
        assert_eq!(v["bound"], false);
        assert!(v.get("port").is_none(), "absent port must not serialize");
        let back: PreviewAvailability = serde_json::from_value(v).unwrap();
        assert_eq!(back, unbound);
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
