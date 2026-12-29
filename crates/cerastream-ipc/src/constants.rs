//! Wire/runtime constants for the cerastream control IPC.
//!
//! Contract: `docs/adr/schema.md`. CeraUI mirrors it in Zod:
//! <https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream>.
//! `tests/conformance.rs` generates the shared cross-language fixtures.

/// JSON-RPC handshake protocol major. Bumped only on a breaking schema change
/// (ADR-0002 §4). Mirrors `PROTOCOL_VERSION` in CeraUI's client.
pub const PROTOCOL_VERSION: &str = "cerastream-ipc/1";

/// Wire schema version defined here and in `docs/adr/schema.md` (ADR-0002 §4).
pub const SCHEMA_VERSION: &str = "0.36.0";

/// Reserved mix limits; runtime support must be negotiated separately.
pub const AUDIO_MIX_MAX_INPUTS: u8 = 4;
pub const AUDIO_MIX_MAX_TRACKS: u8 = 4;
/// Input gain bounds in dB.
pub const AUDIO_GAIN_DB_MIN: f64 = -60.0;
pub const AUDIO_GAIN_DB_MAX: f64 = 12.0;
/// Minimum free-inset side as a fraction of the output frame.
pub const COMPOSITION_RECT_MIN: f64 = 0.125;
/// Negotiated feature tokens; availability is reported by the engine.
pub const AUDIO_MIX_FEATURE: &str = "audio-mix";
pub const COMPOSITION_GEOMETRY_FEATURE: &str = "composition-geometry";
/// `change-config` accepts null selectors as clears, distinct from omission.
/// Consumers must require this token in the running engine's features response.
pub const CAPTURE_SELECTION_CLEAR_FEATURE: &str = "capture-selection-clear";

/// Known session route reasons. Output strings stay open for newer engines.
/// Mirrored by `ROUTE_REASONS` in CeraUI's client.
pub const ROUTE_REASONS: [&str; 12] = [
    "passthrough",
    "passthrough-off",
    "adaptive-active",
    "gop-too-long",
    "gop-unknown",
    "not-compressed",
    "cross-codec",
    "overlay-enabled",
    "caps-change",
    "composition",
    "passthrough-suspended",
    "camera-close-slow",
];

/// Internal recovery bound: 3 × teardown + 2 × (build + connect + play + gate)
/// from `ChangeDeadlines::PRODUCTION` (5, 8, 8, 6, 3 seconds respectively).
/// A later engine todo asserts its derived bound equals this published constant.
pub const INTERNAL_TRANSITION_WORST_CASE_BOUND_MS: u64 = 65_000;

/// Runtime dir holding the control socket. systemd provisions it via
/// `RuntimeDirectory=cerastream`. Mirrors `DEFAULT_IPC_DIR`.
pub const DEFAULT_IPC_DIR: &str = "/run/cerastream";

/// Env override for the IPC dir (tests/dev). Defaults to [`DEFAULT_IPC_DIR`].
/// Mirrors `IPC_DIR_ENV`.
pub const IPC_DIR_ENV: &str = "CERASTREAM_IPC_DIR";

/// Control-plane socket basename (JSON-RPC 2.0 / NDJSON). Mirrors `CONTROL_SOCKET_NAME`.
pub const CONTROL_SOCKET_NAME: &str = "control.sock";

/// Legacy v1 basename. The engine serves preview over loopback WebSocket instead.
pub const PREVIEW_SOCKET_NAME: &str = "preview.sock";

/// Default control-plane socket path. Mirrors `CONTROL_SOCKET_PATH`.
pub const CONTROL_SOCKET_PATH: &str = "/run/cerastream/control.sock";

/// Frozen v1 descriptor value, not a listening socket.
pub const PREVIEW_SOCKET_PATH: &str = "/run/cerastream/preview.sock";

/// Per-line framing cap (ADR-0002 §1): a line longer than this is a fatal framing
/// error that closes the connection. Mirrors `MAX_LINE_BYTES` (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Upper bound (ms) for `reload-config.audio.delay_ms`. Mirrors `AUDIO_DELAY_MAX_MS`
/// in CeraUI's client and CeraUI's `AUDIO_DELAY_MAX` (`streaming.schema.ts`).
pub const AUDIO_DELAY_MAX_MS: u32 = 2000;

/// SRT receive-latency capability range (ms) reported by `get-capabilities`
/// (`latency_range`). Latency is a CONTINUOUS operator control wired to
/// `SRTO_LATENCY`, applied on (re)connect; CeraUI renders these as a slider's
/// min / default / max. `MAX` is the device-side recommended ceiling — an actual
/// receiver may advertise a lower cap, which clamps the applied value. Mirrors
/// `LATENCY_MIN_MS` / `LATENCY_DEFAULT_MS` / `LATENCY_MAX_MS` in CeraUI's client.
pub const LATENCY_MIN_MS: u32 = 100;
pub const LATENCY_DEFAULT_MS: u32 = 1500;
pub const LATENCY_MAX_MS: u32 = 5000;

/// Recommended SRT FEC sender full-config string for `SrtConfig.fec`. The sender
/// defines the complete matrix (staircase 10×10, ARQ on-request); a CeraLive
/// receiver sets just `fec` and adopts it (one-sided negotiation). Set on the
/// egress socket's `SRTO_PACKETFILTER` ONLY against a known FEC-capable receiver.
/// Mirrors `DEFAULT_FEC_CONFIG` in CeraUI's client.
pub const DEFAULT_FEC_CONFIG: &str = "fec,layout:staircase,rows:10,cols:10,arq:onreq";

/// The v1 SRT receive-profile catalog: the preset ids `get-capabilities`
/// advertises in `supported_profiles`. A profile is a named preset CeraUI expands
/// to an SRT/bitrate config; the resolver and the Stream Tuning card read this
/// list to gate which presets the device offers. Mirrors `SUPPORTED_PROFILES` in
/// CeraUI's client.
pub const SUPPORTED_PROFILES: [&str; 5] = [
    "balanced",
    "low-latency",
    "resilient",
    "classic",
    "low-latency-fec",
];

/// Version of the profile catalog [`SUPPORTED_PROFILES`] comes from (semver),
/// echoed by `get-capabilities` as `profile_catalog_version`. Bumped when the
/// preset set or any preset's meaning changes, so a consumer can detect a catalog
/// it does not understand. Mirrors `PROFILE_CATALOG_VERSION` in CeraUI's client.
pub const PROFILE_CATALOG_VERSION: &str = "1.0.0";

/// PipeWire-backed audio capture: the engine addresses capture nodes by
/// `node.name`/`object.serial`, so a source with no ALSA card — a Bluetooth
/// microphone is the first one — is selectable as an ordinary node. Unlike the
/// other tokens this one describes the RUNNING configuration, so an engine
/// configured for ALSA (or built against an image without `pipewiresrc`) omits it
/// even though the constant lists it. Mirrors `PIPEWIRE_CAPTURE_FEATURE` in CeraUI's
/// client.
pub const PIPEWIRE_CAPTURE_FEATURE: &str = "pipewire-capture";

/// Two-leg RK3588 hardware composition through a READY-trialled
/// `rgacompositor`. This is a catalog entry only; the engine filters it from the
/// wire when the element's backend trial fails. Mirrors `COMPOSITION_FEATURE` in
/// CeraUI's client.
pub const COMPOSITION_FEATURE: &str = "composition";

/// Same-connection preparation and attempt-scoped cancellation are supported.
pub const ATTEMPT_SCOPED_START_FEATURE: &str = "attempt-scoped-start";
/// A single-use Prepare can be fenced even without its reply.
pub const PREPARE_START_FENCE_FEATURE: &str = "prepare-start-fence";
/// `subscribe-events` supports a private current lifecycle snapshot.
pub const STATUS_SNAPSHOT_FEATURE: &str = "status-snapshot";
/// `set-meter-targets` meters each local input while idle and reports
/// `audio-level.input_states`.
pub const AUDIO_IDLE_INPUT_METERS_FEATURE: &str = "audio-idle-input-meters";
/// `switch-audio.input_id` re-binds a running mix leg, Start accepts the Source and
/// silent Source legs, and `get-audio-mix` reads the session. The engine filters it
/// from the wire with [`AUDIO_MIX_FEATURE`] when the mix elements are missing.
pub const AUDIO_MIX_SOURCE_FOLLOW_FEATURE: &str = "audio-mix-source-follow";
/// A runtime can observe qualified microphone reports before Start.
pub const MIC_ROUTE_CHECK_FEATURE: &str = "mic-route-check";
/// Lifecycle frames carry the engine's stream identity, vacancy, stop cause and
/// last end; `subscribe-events` accepts `authority`, `stop` accepts a target and
/// cause, and `reload-config` accepts `live_only`.
pub const LIFECYCLE_AUTHORITY_FEATURE: &str = "lifecycle-authority";
/// `change-config` accepts `receipt`; `get-change-receipt` reads the kept
/// terminal by exact key and `ack-change-receipt` retires it.
pub const CHANGE_RECEIPT_FEATURE: &str = "change-receipt";

/// The engine honors `start.video_passthrough: "on"`, the only value that can
/// send a camera's own stream untouched.
pub const VIDEO_PASSTHROUGH_ON_FEATURE: &str = "video-passthrough-on";
pub const PICTURE_SHAPE_FEATURE: &str = "picture-shape";
pub const SOURCE_ORIENTATION_FEATURE: &str = "source-orientation";
/// Live transcode size and rate edits keep the serving camera. Not a Start mode.
pub const LIVE_PROGRAM_OUTPUT_FEATURE: &str = "live-program-output";

/// Reserved `switch-audio.audio_input_id` that binds the addressed leg to silence.
pub const AUDIO_SILENCE_INPUT_ID: &str = "silence";
/// Reserved Start input id of the Source leg; its `device` names what it captures.
pub const AUDIO_SOURCE_INPUT_ID: &str = "source";
/// Reserved Start input id of a Source leg built from silence (`silent: true`).
pub const AUDIO_SILENT_SOURCE_INPUT_ID: &str = "silent-source";

/// The named engine features `get-capabilities` advertises in `features`. This is
/// the fail-closed negotiation contract (todo 16/17): CeraUI sends a new
/// out-of-schema field ONLY when its feature is listed here, so an engine that
/// predates a feature (and would silently ignore the field) never applies a
/// semantic the caller assumed. Mirrors `ENGINE_FEATURES` in CeraUI's client.
///
/// This is the full CATALOG. A token whose capability depends on how the engine is
/// built and configured is filtered out of the advertised array at request time;
/// the wire array is the contract, never this constant.
pub const ENGINE_FEATURES: [&str; 22] = [
    "video-passthrough",
    "input-mode",
    "audio-pcm-spec",
    PIPEWIRE_CAPTURE_FEATURE,
    COMPOSITION_FEATURE,
    "capture-standby",
    "failover-rate-policy",
    COMPOSITION_GEOMETRY_FEATURE,
    AUDIO_MIX_FEATURE,
    CAPTURE_SELECTION_CLEAR_FEATURE,
    ATTEMPT_SCOPED_START_FEATURE,
    STATUS_SNAPSHOT_FEATURE,
    AUDIO_IDLE_INPUT_METERS_FEATURE,
    AUDIO_MIX_SOURCE_FOLLOW_FEATURE,
    MIC_ROUTE_CHECK_FEATURE,
    LIFECYCLE_AUTHORITY_FEATURE,
    CHANGE_RECEIPT_FEATURE,
    VIDEO_PASSTHROUGH_ON_FEATURE,
    PREPARE_START_FENCE_FEATURE,
    PICTURE_SHAPE_FEATURE,
    SOURCE_ORIENTATION_FEATURE,
    LIVE_PROGRAM_OUTPUT_FEATURE,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_path_is_dir_plus_name() {
        assert_eq!(
            CONTROL_SOCKET_PATH,
            format!("{DEFAULT_IPC_DIR}/{CONTROL_SOCKET_NAME}")
        );
        assert_eq!(
            PREVIEW_SOCKET_PATH,
            format!("{DEFAULT_IPC_DIR}/{PREVIEW_SOCKET_NAME}")
        );
    }

    #[test]
    fn line_cap_is_one_mib() {
        assert_eq!(MAX_LINE_BYTES, 1_048_576);
    }

    #[test]
    fn opaque_audio_pcm_support_is_feature_negotiated() {
        assert!(ENGINE_FEATURES.contains(&"audio-pcm-spec"));
    }

    #[test]
    fn pipewire_capture_support_is_feature_negotiated() {
        assert!(ENGINE_FEATURES.contains(&PIPEWIRE_CAPTURE_FEATURE));
        assert_eq!(PIPEWIRE_CAPTURE_FEATURE, "pipewire-capture");
    }

    #[test]
    fn composition_support_is_feature_negotiated() {
        assert!(ENGINE_FEATURES.contains(&COMPOSITION_FEATURE));
        assert_eq!(COMPOSITION_FEATURE, "composition");
    }

    #[test]
    fn every_feature_token_is_listed_once() {
        let mut seen = ENGINE_FEATURES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), ENGINE_FEATURES.len());
    }
}
