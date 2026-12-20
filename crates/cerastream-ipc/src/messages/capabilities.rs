//! `get-capabilities` result types (`schema.md` §"8. get-capabilities").
//!
//! Split out of [`super`] so the capability contract's three tiers live in one
//! place. Every type is re-exported from `messages`, so no import path changed.

use serde::{Deserialize, Serialize};

use super::AudioBackendWire;

/// Capture converter selected for this platform on the running image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlatformConverter {
    #[serde(rename = "librga")]
    Librga,
    #[serde(rename = "v4l2-rga2")]
    V4l2Rga2,
    #[serde(rename = "none")]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelPaths {
    #[serde(rename = "silicon-only")]
    SiliconOnly,
}

/// Audio-capture backends this image can realize and the backend the effective
/// configuration currently selects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioBackendsCaps {
    /// Backends whose required factories are available, in stable preference order.
    pub supported: Vec<AudioBackendWire>,
    /// Backend selected by the effective persisted/per-session configuration.
    pub active: AudioBackendWire,
}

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
    /// Additive: the silicon capture converter selected by the running image.
    /// `none` means no platform converter is available; it never authorizes an
    /// RK3588 software-conversion fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converter: Option<PlatformConverter>,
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
    /// Schema 0.22.0: output codec selected when `start.codec` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_codec: Option<String>,
    /// The encoder's supported bitrate range.
    pub bitrate_range: BitrateRangeCaps,
}

/// Validation state of a measured encoder gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderGateStatus {
    Measured,
    Kept,
    Untested,
}

/// Named encoder qualification gates. The JSON key is the operator-facing
/// capability label, while the Rust field remains a legal identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderGates {
    #[serde(rename = "4k60")]
    pub four_k_60: EncoderGateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One concrete codec path in the engine-owned encoder ladder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderCapability {
    pub codec: String,
    pub max_resolution: String,
    pub max_framerate: u32,
    pub formats: Vec<String>,
    pub gates: EncoderGates,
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
    /// Additive: whether this PLATFORM publishes a hardware preview encoder at
    /// all — the fact that decides whether a hardware-preview toggle may be
    /// offered here.
    ///
    /// It rides `get-capabilities` rather than stream status because it has a
    /// PROCESS lifetime and a consumer reads capabilities while IDLE, which is
    /// exactly when an operator picks the setting; a status-only capability would
    /// be invisible until a stream was already running.
    ///
    /// Three readings, none of them interchangeable: absent ⇒ a legacy producer,
    /// capability UNKNOWN (never assume `false`); `Some(false)` ⇒ this board
    /// publishes no preview encoder, so the toggle must not be offered;
    /// `Some(true)` ⇒ it does. Independent of whether any session is currently
    /// realizing it (`status.preview_encoder_realized`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_hw_capability: Option<bool>,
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
    /// Additive (0.23.0): audio-mix bounds, absent until mixing is supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_mix: Option<super::AudioMixCaps>,
    /// Tier-1 platform-level capabilities.
    pub platform: PlatformCaps,
    /// Tier-3 encoder capabilities.
    pub encoder: EncoderCaps,
    /// Additive per-codec encoder ladder. Empty only when decoding a legacy
    /// producer payload that predates this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encoders: Vec<EncoderCapability>,
    /// Supported video sources in VideoSource-id string space.
    pub sources: Vec<VideoSourceCap>,
    /// Additive (Phase 1.5): true if the engine supports live audio switching.
    /// Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_live_switch: Option<bool>,
    /// Additive: installed audio-capture backends plus the effective active one.
    /// Absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_backends: Option<AudioBackendsCaps>,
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
    /// Absent on old peers, null if supported but unavailable on this socket.
    #[serde(
        default,
        deserialize_with = "super::reload_config::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub prepare_handle: Option<Option<crate::start_attempt::PrepareHandle>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_paths: Option<PixelPaths>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_converter_wire_values_are_stable() {
        // Given every converter capability variant,
        let cases = [
            (PlatformConverter::Librga, "librga"),
            (PlatformConverter::V4l2Rga2, "v4l2-rga2"),
            (PlatformConverter::None, "none"),
        ];

        // When each value is serialized, Then its public string is exact.
        for (converter, expected) in cases {
            assert_eq!(
                serde_json::to_value(converter).expect("serialize"),
                expected
            );
        }
    }

    #[test]
    fn encoder_gate_uses_the_exact_4k60_wire_key() {
        let capability = EncoderCapability {
            codec: "h265".to_string(),
            max_resolution: "3840x2160".to_string(),
            max_framerate: 60,
            formats: vec!["NV12".to_string()],
            gates: EncoderGates {
                four_k_60: EncoderGateStatus::Untested,
                reason: Some("board drill todo 36 pending".to_string()),
            },
        };

        let value = serde_json::to_value(capability).expect("serialize encoder capability");

        assert_eq!(value["gates"]["4k60"], "untested");
        assert_eq!(value["gates"]["reason"], "board drill todo 36 pending");
        assert!(value["gates"].get("four_k_60").is_none());
    }
}
