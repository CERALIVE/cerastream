//! Error-code namespace for the control IPC (ADR-0002 §Error-Code Namespace).
//!
//! Two tiers, both coordinated with CeraUI's Task 7 error table:
//!
//! * **Tier 1** — synchronous RPC errors ([`RpcErrorCode`]). A stable string
//!   `error.data.code` namespaced `cerastream.<domain>.<reason>` plus a numeric
//!   JSON-RPC `error.code`. These mirror `rpcErrorCodeSchema` in CeraUI's client;
//!   the enum is additive-only within the protocol major.
//! * **Tier 2** — asynchronous runtime `error` events ([`ProcessErrorCode`]),
//!   which map 1:1 onto CeraUI's `PROCESS_ERROR_CODES` (the transitional stderr
//!   table), so Task 32 is a table swap rather than a rewrite.
//!
//! Framing/handshake failures use the JSON-RPC **reserved** numeric range
//! (`-32700` parse error, `-32600` invalid request) with a descriptive
//! `data.code` string ([`PROTOCOL_PARSE_ERROR`], [`HANDSHAKE_REQUIRED`]). They are
//! deliberately NOT part of the frozen application enum — they are transport-tier
//! diagnostics, not domain errors.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::start_attempt::StartAttemptId;

/// Tier-1 synchronous RPC error codes (the stable string `error.data.code`).
///
/// Serializes to the dotted `cerastream.<domain>.<reason>` string — the exact
/// wire value the TS `rpcErrorCodeSchema` enum validates. New codes are
/// additive only (ADR-0002 §4) — `audio.device_not_found` was added with
/// `switch-audio` (schema MINOR bump), never a removal/rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcErrorCode {
    #[serde(rename = "cerastream.protocol.unsupported_version")]
    ProtocolUnsupportedVersion,
    #[serde(rename = "cerastream.params.invalid")]
    ParamsInvalid,
    #[serde(rename = "cerastream.state.not_streaming")]
    StateNotStreaming,
    #[serde(rename = "cerastream.state.already_streaming")]
    StateAlreadyStreaming,
    #[serde(rename = "cerastream.state.not_owner")]
    StateNotOwner,
    #[serde(rename = "cerastream.state.start_cancelled")]
    StateStartCancelled,
    #[serde(rename = "cerastream.state.attempt_capacity")]
    StateAttemptCapacity,
    #[serde(rename = "cerastream.state.stop_retiring")]
    StateStopRetiring,
    #[serde(rename = "cerastream.state.change_receipt_capacity")]
    StateChangeReceiptCapacity,
    #[serde(rename = "cerastream.device.not_found")]
    DeviceNotFound,
    #[serde(rename = "cerastream.audio.device_not_found")]
    AudioDeviceNotFound,
    #[serde(rename = "cerastream.bitrate.out_of_range")]
    BitrateOutOfRange,
    #[serde(rename = "cerastream.preview.unsupported_tier")]
    PreviewUnsupportedTier,
    #[serde(rename = "cerastream.internal")]
    Internal,
}

impl RpcErrorCode {
    /// The stable dotted string code (matches the serde rename / TS enum value).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolUnsupportedVersion => "cerastream.protocol.unsupported_version",
            Self::ParamsInvalid => "cerastream.params.invalid",
            Self::StateNotStreaming => "cerastream.state.not_streaming",
            Self::StateAlreadyStreaming => "cerastream.state.already_streaming",
            Self::StateNotOwner => "cerastream.state.not_owner",
            Self::StateStartCancelled => "cerastream.state.start_cancelled",
            Self::StateAttemptCapacity => "cerastream.state.attempt_capacity",
            Self::StateStopRetiring => "cerastream.state.stop_retiring",
            Self::StateChangeReceiptCapacity => "cerastream.state.change_receipt_capacity",
            Self::DeviceNotFound => "cerastream.device.not_found",
            Self::AudioDeviceNotFound => "cerastream.audio.device_not_found",
            Self::BitrateOutOfRange => "cerastream.bitrate.out_of_range",
            Self::PreviewUnsupportedTier => "cerastream.preview.unsupported_tier",
            Self::Internal => "cerastream.internal",
        }
    }

    /// The numeric JSON-RPC `error.code` for this Tier-1 code. Mirrors
    /// `RPC_ERROR_NUMERIC` in CeraUI's client: `-32000…-32099` is the JSON-RPC
    /// application range; `-32602` / `-32603` are the reserved invalid-params /
    /// internal-error codes (schema.md Error codes table).
    #[must_use]
    pub const fn numeric(self) -> i32 {
        match self {
            Self::ProtocolUnsupportedVersion => -32000,
            Self::ParamsInvalid => -32602,
            Self::StateNotStreaming => -32001,
            Self::StateAlreadyStreaming => -32002,
            Self::StateNotOwner => -32007,
            Self::StateStartCancelled => -32008,
            Self::StateAttemptCapacity => -32009,
            Self::StateStopRetiring => -32010,
            Self::StateChangeReceiptCapacity => -32011,
            Self::DeviceNotFound => -32003,
            Self::AudioDeviceNotFound => -32006,
            Self::BitrateOutOfRange => -32004,
            Self::PreviewUnsupportedTier => -32005,
            Self::Internal => -32603,
        }
    }

    /// The Tier-1 codes, in schema.md order (count-assertion source).
    pub const ALL: [Self; 14] = [
        Self::ProtocolUnsupportedVersion,
        Self::ParamsInvalid,
        Self::StateNotStreaming,
        Self::StateAlreadyStreaming,
        Self::StateNotOwner,
        Self::StateStartCancelled,
        Self::StateAttemptCapacity,
        Self::StateStopRetiring,
        Self::StateChangeReceiptCapacity,
        Self::DeviceNotFound,
        Self::AudioDeviceNotFound,
        Self::BitrateOutOfRange,
        Self::PreviewUnsupportedTier,
        Self::Internal,
    ];
}

impl std::fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// JSON-RPC reserved-range numeric code for a parse error. The line was within
/// the size cap but was not valid JSON / JSON-RPC.
pub const PARSE_ERROR_NUMERIC: i32 = -32700;

/// JSON-RPC reserved-range numeric code for an invalid request (e.g. a non-`hello`
/// first call before the handshake completes).
pub const INVALID_REQUEST_NUMERIC: i32 = -32600;

/// JSON-RPC reserved-range numeric code for an unknown method.
pub const METHOD_NOT_FOUND_NUMERIC: i32 = -32601;

/// Descriptive `data.code` for an unknown method. NOT part of the frozen Tier-1
/// application enum — a transport-tier diagnostic.
pub const METHOD_NOT_FOUND: &str = "cerastream.protocol.method_not_found";

/// Descriptive `data.code` for a recoverable parse error. NOT part of the frozen
/// Tier-1 application enum — a transport-tier diagnostic (ADR-0002 §1).
pub const PROTOCOL_PARSE_ERROR: &str = "cerastream.protocol.parse_error";

/// Descriptive `data.code` for a pre-handshake non-`hello` call. NOT part of the
/// frozen Tier-1 application enum — a handshake-tier diagnostic (ADR-0002 §4).
pub const HANDSHAKE_REQUIRED: &str = "cerastream.protocol.handshake_required";

/// Tier-2 asynchronous runtime error-event codes (the `error` event `code` field).
///
/// Maps **1:1** onto CeraUI's `PROCESS_ERROR_CODES`. Serializes to the snake_case
/// wire strings the TS `processErrorCodeSchema` enum validates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessErrorCode {
    SrtlaInitialConnectFailed,
    SrtlaNoConnections,
    CaptureAudioError,
    CaptureVideoError,
    PipelineStall,
    SrtConnectFailed,
    SrtConnectionLost,
    /// Additive (Task 41): a capture device the engine can still see on the USB
    /// bus is permanently unusable, and the engine has exhausted its own
    /// recovery. Distinct from [`CaptureVideoError`](Self::CaptureVideoError),
    /// which is a *retryable* capture failure — this one tells the operator that
    /// only physical intervention will help, so the UI must stop implying a wait
    /// will fix it. Always carries a [`CaptureUnrecoverableReason`].
    CaptureUnrecoverable,
}

/// Machine-readable cause of a failed capture pre-flight probe. This is carried
/// additively on `capture_video_error` events and in start-RPC `error.data`;
/// [`ProcessErrorCode`] remains unchanged so older closed-enum consumers keep the
/// event and simply strip this field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureCause {
    NegotiationFailed,
    NoSignal,
    DeviceBusy,
    NoSiliconConverter,
    #[serde(rename = "decoder-unavailable")]
    DecoderUnavailable,
    #[serde(rename = "software-pixel-path-rejected")]
    SoftwarePixelPathRejected,
    #[serde(rename = "composition-unsupported")]
    CompositionUnsupported,
    #[serde(rename = "secondary-unavailable")]
    SecondaryUnavailable,
    #[serde(rename = "unsupported-format")]
    UnsupportedFormat,
    #[serde(rename = "interlaced-unsupported")]
    InterlacedUnsupported,
    #[serde(rename = "source-changed")]
    SourceChanged,
}

/// One capture device and the typed reason its start probe rejected it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureCauseEntry {
    pub device: String,
    pub cause: CaptureCause,
}

/// Why a capture device became [`ProcessErrorCode::CaptureUnrecoverable`] — the
/// `reason` field of the event.
///
/// Additive (Task 41). Serializes to snake_case, mirroring the Tier-2 code enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureUnrecoverableReason {
    /// The USB device is still enumerated with a driver bound, but it exposes no
    /// `/dev/video*` node and did not regain one within the observation window.
    /// Recovery was not attempted because the device-level re-probe is disabled.
    NodeAbsentReprobeDisabled,
    /// The bounded one-shot re-probe ran and the device never re-enumerated.
    ReprobeNoReenumeration,
    /// The device re-enumerated after the re-probe but came back as a *different*
    /// device — the stable-identity barrier rejected it, so nothing may be
    /// silently repointed at it.
    ReprobeIdentityChanged,
    /// The device re-enumerated with its identity intact but still exposes no
    /// video node, so the re-probe fixed nothing.
    ReprobeNodeStillAbsent,
    /// The re-probe could not be performed at all (sysfs attribute missing or not
    /// writable).
    ReprobeUnavailable,
}

impl CaptureUnrecoverableReason {
    /// The stable snake_case wire value (matches the serde rename).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NodeAbsentReprobeDisabled => "node_absent_reprobe_disabled",
            Self::ReprobeNoReenumeration => "reprobe_no_reenumeration",
            Self::ReprobeIdentityChanged => "reprobe_identity_changed",
            Self::ReprobeNodeStillAbsent => "reprobe_node_still_absent",
            Self::ReprobeUnavailable => "reprobe_unavailable",
        }
    }

    /// Every reason, for the count assertion that keeps the enum and the TS
    /// binding schema in lockstep.
    pub const ALL: [Self; 5] = [
        Self::NodeAbsentReprobeDisabled,
        Self::ReprobeNoReenumeration,
        Self::ReprobeIdentityChanged,
        Self::ReprobeNodeStillAbsent,
        Self::ReprobeUnavailable,
    ];
}

impl std::fmt::Display for CaptureUnrecoverableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Origin of a Tier-2 runtime error (the notification channel CeraUI routes on).
/// Mirrors `processErrorSourceSchema` (`"srtla" | "engine"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessErrorSource {
    Srtla,
    Engine,
}

/// A domain failure an [`crate::EngineControl`] implementation returns. The IPC
/// layer maps each variant onto a Tier-1 [`RpcErrorCode`] + a human message.
/// Keeping this enum in the IPC crate (not core) preserves the decoupling: the
/// engine reports a typed failure, the IPC layer owns the wire mapping.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EngineError {
    /// A command requires an active stream but none is running.
    #[error("no active stream")]
    NotStreaming,
    /// `start` was called while a stream runs or still holds the engine.
    #[error("already streaming, or the previous stream has not been released yet")]
    AlreadyStreaming,
    #[error("no matching Start attempt")]
    NotOwner,
    #[error("Start attempt cancelled")]
    StartCancelled,
    #[error("no Start attempt reservations available")]
    AttemptCapacity,
    /// A receipt-keeping `change-config` found the receipt table full.
    #[error("no change receipt reservations available")]
    ChangeReceiptCapacity,
    #[error("Stop is waiting for the committed stream to release")]
    StopRetiring(StartAttemptId),
    /// A request parameter has no realizable graph mapping (unsupported
    /// resolution/framerate, unknown pipeline id, or a codec the platform cannot
    /// encode — e.g. Generic + H.265). Maps to `cerastream.params.invalid`.
    #[error("invalid params: {0}")]
    ParamsInvalid(String),
    /// Every requested capture source failed its bounded pre-flight. The message
    /// keeps the stable `capture-source-unavailable` token while the structured
    /// entries become `error.data.capture_causes` at the IPC boundary.
    #[error("invalid params: {message}")]
    CaptureUnavailable {
        message: String,
        capture_causes: Vec<CaptureCauseEntry>,
    },
    /// A `change-config` would rebuild a session whose SRT input has no video.
    #[error(
        "invalid params: srt-input-unavailable: the SRT input has no video; apply this change \
         once its publisher is back"
    )]
    SrtInputUnavailable,
    #[error("invalid params: no-picture-to-match")]
    NoPictureToMatch,
    #[error("invalid params: source-orientation-unavailable")]
    SourceOrientationUnavailable,
    #[error("invalid params: shape-unsupported-with-composition: two cameras require widescreen")]
    ShapeUnsupportedWithComposition,
    /// `switch-input` referenced an unknown input id.
    #[error("device not found: {0}")]
    DeviceNotFound(String),
    /// `switch-audio` referenced an unknown audio input id (distinct from the
    /// video [`DeviceNotFound`](Self::DeviceNotFound) so callers can tell them apart).
    #[error("audio device not found: {0}")]
    AudioDeviceNotFound(String),
    /// A requested bitrate fell outside the configured `[min, max]` range.
    #[error("bitrate {got} out of range [{min}, {max}]")]
    BitrateOutOfRange { min: u32, max: u32, got: u32 },
    /// The requested preview tier is not available.
    #[error("preview tier not available: {0}")]
    PreviewUnsupportedTier(String),
    /// An overlapping preference save replaced a still-pending idle reload.
    #[error("idle audio backend reload superseded by a newer save")]
    AudioBackendReloadSuperseded,
    /// An engine-internal failure (maps to `cerastream.internal`).
    #[error("internal engine error: {0}")]
    Internal(String),
}

impl EngineError {
    /// The Tier-1 wire code this failure maps to.
    #[must_use]
    pub fn rpc_code(&self) -> RpcErrorCode {
        match self {
            Self::NotStreaming => RpcErrorCode::StateNotStreaming,
            Self::AlreadyStreaming => RpcErrorCode::StateAlreadyStreaming,
            Self::NotOwner => RpcErrorCode::StateNotOwner,
            Self::StartCancelled => RpcErrorCode::StateStartCancelled,
            Self::AttemptCapacity => RpcErrorCode::StateAttemptCapacity,
            Self::ChangeReceiptCapacity => RpcErrorCode::StateChangeReceiptCapacity,
            Self::StopRetiring(_) => RpcErrorCode::StateStopRetiring,
            Self::ParamsInvalid(_) => RpcErrorCode::ParamsInvalid,
            Self::CaptureUnavailable { .. }
            | Self::SrtInputUnavailable
            | Self::NoPictureToMatch
            | Self::SourceOrientationUnavailable
            | Self::ShapeUnsupportedWithComposition => RpcErrorCode::ParamsInvalid,
            Self::DeviceNotFound(_) => RpcErrorCode::DeviceNotFound,
            Self::AudioDeviceNotFound(_) => RpcErrorCode::AudioDeviceNotFound,
            Self::BitrateOutOfRange { .. } => RpcErrorCode::BitrateOutOfRange,
            Self::PreviewUnsupportedTier(_) => RpcErrorCode::PreviewUnsupportedTier,
            Self::AudioBackendReloadSuperseded | Self::Internal(_) => RpcErrorCode::Internal,
        }
    }

    /// Additive application error data beyond the stable `data.code` field.
    #[must_use]
    pub fn rpc_data(&self) -> Option<Value> {
        match self {
            Self::CaptureUnavailable { capture_causes, .. } => {
                Some(json!({ "capture_causes": capture_causes }))
            }
            Self::AudioBackendReloadSuperseded => {
                Some(json!({ "reason": "audio-backend-reload-superseded" }))
            }
            Self::SrtInputUnavailable => Some(json!({ "reason": "srt-input-unavailable" })),
            Self::NoPictureToMatch => Some(json!({"reason":"no-picture-to-match"})),
            Self::SourceOrientationUnavailable => {
                Some(json!({"reason":"source-orientation-unavailable"}))
            }
            Self::ShapeUnsupportedWithComposition => {
                Some(json!({"reason":"shape-unsupported-with-composition"}))
            }
            Self::StopRetiring(attempt_id) => Some(json!({ "attempt_id": attempt_id })),
            Self::ChangeReceiptCapacity => Some(json!({
                "reason": crate::config_change::CHANGE_RECEIPT_CAPACITY
            })),
            Self::NotStreaming
            | Self::AlreadyStreaming
            | Self::NotOwner
            | Self::StartCancelled
            | Self::AttemptCapacity
            | Self::ParamsInvalid(_)
            | Self::DeviceNotFound(_)
            | Self::AudioDeviceNotFound(_)
            | Self::BitrateOutOfRange { .. }
            | Self::PreviewUnsupportedTier(_)
            | Self::Internal(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_srt_input_is_named_beside_its_code() {
        let error = EngineError::SrtInputUnavailable;
        assert_eq!(error.rpc_code(), RpcErrorCode::ParamsInvalid);
        assert_eq!(
            error.rpc_data(),
            Some(json!({ "reason": "srt-input-unavailable" }))
        );
    }

    #[test]
    fn tier1_codes_serialize_to_dotted_strings() {
        let j = serde_json::to_string(&RpcErrorCode::BitrateOutOfRange).unwrap();
        assert_eq!(j, "\"cerastream.bitrate.out_of_range\"");
        // as_str() and the serde rename agree.
        for code in RpcErrorCode::ALL {
            let via_serde = serde_json::to_string(&code).unwrap();
            assert_eq!(via_serde, format!("\"{}\"", code.as_str()));
        }
    }

    #[test]
    fn display_delegates_to_as_str() {
        for code in RpcErrorCode::ALL {
            assert_eq!(format!("{code}"), code.as_str());
        }
    }

    #[test]
    fn tier1_numeric_mapping_matches_schema() {
        assert_eq!(RpcErrorCode::ProtocolUnsupportedVersion.numeric(), -32000);
        assert_eq!(RpcErrorCode::ParamsInvalid.numeric(), -32602);
        assert_eq!(RpcErrorCode::StateNotStreaming.numeric(), -32001);
        assert_eq!(RpcErrorCode::StateAlreadyStreaming.numeric(), -32002);
        assert_eq!(RpcErrorCode::StateNotOwner.numeric(), -32007);
        assert_eq!(RpcErrorCode::StateStartCancelled.numeric(), -32008);
        assert_eq!(RpcErrorCode::StateAttemptCapacity.numeric(), -32009);
        assert_eq!(RpcErrorCode::StateChangeReceiptCapacity.numeric(), -32011);
        assert_eq!(RpcErrorCode::DeviceNotFound.numeric(), -32003);
        assert_eq!(RpcErrorCode::AudioDeviceNotFound.numeric(), -32006);
        assert_eq!(RpcErrorCode::BitrateOutOfRange.numeric(), -32004);
        assert_eq!(RpcErrorCode::PreviewUnsupportedTier.numeric(), -32005);
        assert_eq!(RpcErrorCode::Internal.numeric(), -32603);
    }

    #[test]
    fn tier2_codes_serialize_to_snake_case() {
        assert_eq!(
            serde_json::to_string(&ProcessErrorCode::SrtlaInitialConnectFailed).unwrap(),
            "\"srtla_initial_connect_failed\""
        );
        assert_eq!(
            serde_json::to_string(&ProcessErrorCode::SrtConnectionLost).unwrap(),
            "\"srt_connection_lost\""
        );
    }

    #[test]
    fn capture_unrecoverable_serializes_to_its_wire_code() {
        assert_eq!(
            serde_json::to_string(&ProcessErrorCode::CaptureUnrecoverable).unwrap(),
            "\"capture_unrecoverable\""
        );
    }

    #[test]
    fn capture_unrecoverable_reasons_serialize_to_snake_case() {
        for reason in CaptureUnrecoverableReason::ALL {
            assert_eq!(
                serde_json::to_string(&reason).unwrap(),
                format!("\"{}\"", reason.as_str()),
                "as_str() and the serde rename must agree"
            );
            assert_eq!(format!("{reason}"), reason.as_str());
        }
        assert_eq!(
            serde_json::to_string(&CaptureUnrecoverableReason::ReprobeIdentityChanged).unwrap(),
            "\"reprobe_identity_changed\""
        );
    }

    #[test]
    fn capture_unrecoverable_reasons_round_trip_from_the_wire() {
        for reason in CaptureUnrecoverableReason::ALL {
            let wire = format!("\"{}\"", reason.as_str());
            let parsed: CaptureUnrecoverableReason = serde_json::from_str(&wire).unwrap();
            assert_eq!(parsed, reason);
        }
    }

    #[test]
    fn engine_error_maps_to_tier1() {
        assert_eq!(
            EngineError::NotStreaming.rpc_code(),
            RpcErrorCode::StateNotStreaming
        );
        assert_eq!(
            EngineError::BitrateOutOfRange {
                min: 500,
                max: 6000,
                got: 9000
            }
            .rpc_code(),
            RpcErrorCode::BitrateOutOfRange
        );
        assert_eq!(
            EngineError::ParamsInvalid("unsupported framerate 24 fps".to_string()).rpc_code(),
            RpcErrorCode::ParamsInvalid
        );
    }
}
