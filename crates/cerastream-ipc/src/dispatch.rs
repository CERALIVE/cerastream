//! Request → engine dispatch (ADR-0002 §6, "Error Flow").
//!
//! This module is **dispatch only** — no business logic. It validates params
//! against the typed schema, invokes the matching [`EngineControl`] method, and
//! classifies the outcome. Subscriptions and the handshake are recognised here but
//! their side effects (starting the event forwarder, marking the connection
//! handshaked) are applied by the server, which owns connection state.

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config_change::ChangeReceiptKey;
use crate::engine::EngineControl;
use crate::error::{
    EngineError, RpcErrorCode, HANDSHAKE_REQUIRED, INVALID_REQUEST_NUMERIC, METHOD_NOT_FOUND,
    METHOD_NOT_FOUND_NUMERIC,
};
use crate::messages::{
    ChangeConfigParams, EventTopic, HelloParams, HelloResult, ListDevicesParams,
    PreviewSessionParams, ReloadConfigParams, SetAudioMixParams, SetBitrateParams,
    SetEdidProfileParams, SetMeterTargetsParams, StartParams, StopParams, SubscribeEventsParams,
    SwitchAudioParams, SwitchInputParams,
};
use crate::protocol::{ErrorResponse, RequestId};
use crate::start_attempt::{FencePrepare, PrepareStartParams};
use crate::stream_history::PreviousStream;

/// Static handshake reply values the server presents on `hello`.
#[derive(Debug, Clone)]
pub struct HandshakeConfig {
    /// Protocol major this server speaks (e.g. `"cerastream-ipc/1"`).
    pub protocol: String,
    /// IPC schema version.
    pub schema_version: String,
    /// cerastream engine CalVer build string.
    pub engine_version: String,
    pub previous_stream: Option<PreviousStream>,
}

impl Default for HandshakeConfig {
    fn default() -> Self {
        Self {
            protocol: crate::constants::PROTOCOL_VERSION.to_owned(),
            schema_version: crate::constants::SCHEMA_VERSION.to_owned(),
            engine_version: crate::version().to_owned(),
            previous_stream: None,
        }
    }
}

/// A successful dispatch outcome. The server turns each into a wire reply and, for
/// the two stateful variants, applies the connection-state side effect.
#[derive(Debug)]
pub enum Dispatch {
    /// A plain success result to return to the client.
    Reply(Value),
    /// `hello` succeeded: reply with the result and mark the connection handshaked.
    Handshake(Value),
    /// `subscribe-events` succeeded: reply with the result and start forwarding the
    /// given topics to this connection.
    Subscribe {
        result: Value,
        topics: Vec<EventTopic>,
        status_snapshot: bool,
        /// Only lifecycle status frames, resynced after any loss.
        authority: bool,
    },
}

/// A dispatch failure, carrying everything needed to build the wire error response.
#[derive(Debug)]
pub enum DispatchError {
    /// An application Tier-1 error (a member of the frozen `rpcErrorCodeSchema` enum).
    Application {
        code: RpcErrorCode,
        message: String,
        data: Option<Value>,
    },
    /// A reserved-range protocol error (handshake/method-not-found): NOT a member of
    /// the frozen Tier-1 enum — a transport-tier diagnostic.
    Protocol {
        numeric: i32,
        data_code: &'static str,
        message: String,
    },
}

impl DispatchError {
    fn application(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self::Application {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Build the wire error response for this failure under request `id`.
    #[must_use]
    pub fn into_response(self, id: Option<RequestId>) -> ErrorResponse {
        match self {
            Self::Application {
                code,
                message,
                data,
            } => ErrorResponse::application(id, code, message, data),
            Self::Protocol {
                numeric,
                data_code,
                message,
            } => ErrorResponse::protocol(id, numeric, data_code, message),
        }
    }
}

fn invalid_params(e: impl std::fmt::Display) -> DispatchError {
    DispatchError::application(RpcErrorCode::ParamsInvalid, e.to_string())
}

/// Reject `start` params whose transport/bitrate fields are structurally invalid,
/// before the engine is touched. A zero SRT port never connects; a zero or
/// inverted (`min > max`) bitrate range cannot drive the balancer.
fn validate_start_params(p: &StartParams) -> Result<(), DispatchError> {
    if p.srt.port == 0 {
        return Err(invalid_params("srt.port must be in 1..=65535"));
    }
    let (min, max) = (p.bitrate.min_bitrate, p.bitrate.max_bitrate);
    if min == 0 || max == 0 {
        return Err(invalid_params(
            "bitrate.min_bitrate and bitrate.max_bitrate must be >= 1",
        ));
    }
    if min > max {
        return Err(invalid_params(format!(
            "bitrate.min_bitrate ({min}) must not exceed bitrate.max_bitrate ({max})"
        )));
    }
    Ok(())
}

/// Reject a `reload-config` audio delay that exceeds the engine clamp bound
/// [`crate::constants::AUDIO_DELAY_MAX_MS`], rather than silently clamping it,
/// and a bitrate update that is structurally unusable on the wire.
///
/// Only what is decidable HERE is decided here: a zero bound, and an inverted
/// pair when the request carries both halves. A partial update is completable
/// only against the bounds the live session is under, which this layer cannot
/// see — the engine resolves and rejects that pair before it mutates anything.
fn validate_reload_config(p: &ReloadConfigParams) -> Result<(), DispatchError> {
    if p.live_only == Some(true) && p.stream_id.is_none() {
        return Err(invalid_params("live_only requires stream_id"));
    }
    if let Some(delay) = p.audio.as_ref().and_then(|a| a.delay_ms) {
        let max = crate::constants::AUDIO_DELAY_MAX_MS;
        if delay > max {
            return Err(invalid_params(format!(
                "audio.delay_ms ({delay}) must not exceed {max}"
            )));
        }
    }
    if let Some(bitrate) = p.bitrate.as_ref() {
        for (field, value) in [
            ("min_bitrate", bitrate.min_bitrate),
            ("max_bitrate", bitrate.max_bitrate),
        ] {
            if value == Some(0) {
                return Err(invalid_params(format!("bitrate.{field} must be >= 1")));
            }
        }
        if let (Some(min), Some(max)) = (bitrate.min_bitrate, bitrate.max_bitrate) {
            if min > max {
                return Err(invalid_params(format!(
                    "bitrate.min_bitrate ({min}) must not exceed bitrate.max_bitrate ({max})"
                )));
            }
        }
    }
    Ok(())
}

/// Reject a target list the meter cannot report unambiguously: more targets than a
/// program has inputs, or two targets sharing the `input_id` states are keyed by.
fn validate_meter_targets(p: &SetMeterTargetsParams) -> Result<(), DispatchError> {
    let max = usize::from(crate::constants::AUDIO_MIX_MAX_INPUTS);
    if p.targets.len() > max {
        return Err(invalid_params(format!(
            "meter-targets-too-many: {} targets exceed the maximum of {max}",
            p.targets.len()
        )));
    }
    for (i, target) in p.targets.iter().enumerate() {
        if p.targets[..i].iter().any(|t| t.input_id == target.input_id) {
            return Err(invalid_params(format!(
                "meter-targets-duplicate-input: input_id {:?} is listed twice",
                target.input_id
            )));
        }
    }
    Ok(())
}

fn required<T: DeserializeOwned>(params: Option<Value>) -> Result<T, DispatchError> {
    let v = params.ok_or_else(|| invalid_params("missing required params"))?;
    serde_json::from_value(v).map_err(invalid_params)
}

fn optional<T: DeserializeOwned>(params: Option<Value>) -> Result<Option<T>, DispatchError> {
    match params {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v).map(Some).map_err(invalid_params),
    }
}

fn optional_or_default<T: DeserializeOwned + Default>(
    params: Option<Value>,
) -> Result<T, DispatchError> {
    Ok(optional(params)?.unwrap_or_default())
}

// These keys are named proofs, not positional tuples. In particular a malformed
// keyed request must never select the legacy parameterless path.
fn prepare_key<T: DeserializeOwned>(params: Option<Value>) -> Result<T, DispatchError> {
    match params {
        Some(value @ Value::Object(_)) => {
            serde_json::from_value(value).map_err(|_| invalid_params("invalid preparation key"))
        }
        _ => Err(invalid_params("expected a preparation key object")),
    }
}

pub(crate) fn engine_fail(e: EngineError) -> DispatchError {
    DispatchError::Application {
        code: e.rpc_code(),
        message: e.to_string(),
        data: e.rpc_data(),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, DispatchError> {
    serde_json::to_value(v)
        .map_err(|e| DispatchError::application(RpcErrorCode::Internal, e.to_string()))
}

/// Dispatch one request method against the engine.
///
/// `handshaked` is the connection's current handshake state: before it is set,
/// only `hello` is accepted; every other method is rejected with a
/// handshake-required protocol error.
pub async fn handle_method(
    engine: &dyn EngineControl,
    handshake: &HandshakeConfig,
    handshaked: bool,
    method: &str,
    params: Option<Value>,
) -> Result<Dispatch, DispatchError> {
    handle_connected_method(engine, handshake, handshaked, None, method, params).await
}

pub(crate) async fn handle_connected_method(
    engine: &dyn EngineControl,
    handshake: &HandshakeConfig,
    handshaked: bool,
    negotiated: Option<crate::start_attempt::StartConnection>,
    method: &str,
    params: Option<Value>,
) -> Result<Dispatch, DispatchError> {
    if method == "hello" {
        return handle_hello(handshake, params);
    }
    if !handshaked {
        return Err(DispatchError::Protocol {
            numeric: INVALID_REQUEST_NUMERIC,
            data_code: HANDSHAKE_REQUIRED,
            message: "first call must be `hello`".to_owned(),
        });
    }

    match method {
        "set-audio-mix" => {
            let p: SetAudioMixParams = required(params)?;
            engine
                .set_audio_mix(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "set-meter-targets" => {
            let p: SetMeterTargetsParams = required(params)?;
            validate_meter_targets(&p)?;
            engine
                .set_meter_targets(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "get-audio-mix" => {
            let _: Option<serde_json::Map<String, Value>> = optional(params)?;
            engine
                .get_audio_mix()
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "check-mic-routes" => {
            let p: crate::mic_routes::CheckMicRoutesParams =
                required(params).map_err(|_| invalid_params("mic-route-request-invalid"))?;
            if p.operation.expected().is_some_and(|proofs| {
                proofs.len() > usize::from(crate::constants::AUDIO_MIX_MAX_INPUTS)
                    || proofs
                        .iter()
                        .any(|proof| !crate::mic_routes::valid_proof(proof))
            }) {
                return Err(invalid_params("mic-route-proof-invalid"));
            }
            engine
                .check_mic_routes(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "prepare-start" => {
            let keyed = match params {
                None | Some(Value::Null) => None,
                _ => Some(prepare_key::<PrepareStartParams>(params)?),
            };
            let connection = negotiated.ok_or_else(|| engine_fail(EngineError::NotOwner))?;
            let prepared = match keyed {
                None => engine.prepare_start(connection).await,
                Some(key) => {
                    engine
                        .prepare_start_with_handle(connection, Some(key.prepare_handle))
                        .await
                }
            }
            .map_err(engine_fail)?;
            to_value(prepared).map(Dispatch::Reply)
        }
        "fence-prepare" => {
            let key: FencePrepare = prepare_key(params)?;
            engine.fence_prepare(key).map_err(engine_fail)?;
            to_value(key.fenced()).map(Dispatch::Reply)
        }
        "start" => dispatch_start(engine, negotiated, params).await,
        "start-verified" => dispatch_verified_start(engine, negotiated, params).await,
        "cancel-start" => {
            let result = engine
                .cancel_start(required(params)?)
                .await
                .map_err(engine_fail)?;
            to_value(result).map(Dispatch::Reply)
        }
        "stop" => {
            let p: Option<StopParams> = optional(params)?;
            engine
                .stop(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "reload-config" => {
            let p: ReloadConfigParams = optional_or_default(params)?;
            validate_reload_config(&p)?;
            engine
                .reload_config(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "set-bitrate" => {
            let p: SetBitrateParams = required(params)?;
            engine
                .set_bitrate(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "request-keyframe" => {
            let _: Option<serde_json::Map<String, Value>> = optional(params)?;
            engine
                .request_keyframe()
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "hdmirx.setEdidProfile" => {
            let p: SetEdidProfileParams = required(params)?;
            engine
                .set_edid_profile(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "change-config" => {
            if params
                .as_ref()
                .is_some_and(|p| p.get("source_orientation").is_some())
            {
                return Err(invalid_params(
                    "source_orientation is only accepted on start",
                ));
            }
            if params
                .as_ref()
                .is_some_and(|p| p.get("locked_size").is_some())
            {
                return Err(invalid_params("locked_size is only accepted on start"));
            }
            let p: ChangeConfigParams = required(params)?;
            if p.is_empty() {
                return Err(DispatchError::application(
                    RpcErrorCode::ParamsInvalid,
                    "change-config requires at least one field to change".to_owned(),
                ));
            }
            engine
                .change_config(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "get-change-receipt" => {
            let key: ChangeReceiptKey = required(params)?;
            engine
                .get_change_receipt(key)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "ack-change-receipt" => {
            let key: ChangeReceiptKey = required(params)?;
            engine
                .ack_change_receipt(key)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "list-switch-targets" => {
            let _: Option<serde_json::Map<String, Value>> = optional(params)?;
            engine
                .list_switch_targets()
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "switch-input" => {
            let p: SwitchInputParams = required(params)?;
            engine
                .switch_input(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "switch-audio" => {
            let p: SwitchAudioParams = required(params)?;
            engine
                .switch_audio(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "list-devices" => {
            let p: Option<ListDevicesParams> = optional(params)?;
            engine
                .list_devices(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "subscribe-events" => handle_subscribe(params),
        "preview-session" => {
            let p: PreviewSessionParams = required(params)?;
            engine
                .preview_session(p)
                .await
                .map_err(engine_fail)
                .and_then(to_value)
                .map(Dispatch::Reply)
        }
        "get-capabilities" => engine
            .get_capabilities()
            .await
            .map_err(engine_fail)
            .and_then(to_value)
            .map(Dispatch::Reply),
        _ => Err(DispatchError::Protocol {
            numeric: METHOD_NOT_FOUND_NUMERIC,
            data_code: METHOD_NOT_FOUND,
            message: format!("unknown method `{method}`"),
        }),
    }
}

async fn dispatch_start(
    engine: &dyn EngineControl,
    negotiated: Option<crate::start_attempt::StartConnection>,
    params: Option<Value>,
) -> Result<Dispatch, DispatchError> {
    use crate::start_attempt::StartRequest;

    // Keep malformed proof values out of errors on the ordinary Start path.
    if params
        .as_ref()
        .is_some_and(|value| value.get("mic_route_proofs").is_some())
    {
        return Err(invalid_params("mic-route-proof-requires-verified-start"));
    }
    // Flattened Serde structs require a map. Without the attempt key, preserve
    // the original Start decoder, including positional requests and error text.
    let StartRequest { config, attempt_id } = if params
        .as_ref()
        .is_some_and(|value| value.get("attempt_id").is_some())
    {
        required(params)?
    } else {
        StartRequest {
            config: required(params)?,
            attempt_id: None,
        }
    };
    validate_start_params(&config)?;
    match attempt_id {
        None => to_value(engine.start(config).await.map_err(engine_fail)?),
        Some(attempt_id) => {
            let connection = negotiated.ok_or_else(|| engine_fail(EngineError::NotOwner))?;
            let started = engine
                .start_attempt(config, attempt_id.clone(), connection)
                .await
                .map_err(engine_fail)?;
            to_value(crate::start_attempt::AttemptStartResult {
                started,
                attempt_id,
            })
        }
    }
    .map(Dispatch::Reply)
}

async fn dispatch_verified_start(
    engine: &dyn EngineControl,
    negotiated: Option<crate::start_attempt::StartConnection>,
    params: Option<Value>,
) -> Result<Dispatch, DispatchError> {
    use crate::start_attempt::{AttemptStartResult, VerifiedStartRequest};

    let Some(object) = params.as_ref().and_then(Value::as_object) else {
        return Err(invalid_params("mic-route-request-invalid"));
    };
    if !object.contains_key("mic_route_proofs") {
        return Err(invalid_params("mic-route-proof-required"));
    }
    if !object.contains_key("attempt_id") {
        return Err(engine_fail(EngineError::NotOwner));
    }
    let VerifiedStartRequest {
        config,
        attempt_id,
        mic_route_proofs,
    } = required(params).map_err(|_| invalid_params("mic-route-request-invalid"))?;
    validate_start_params(&config)?;
    let connection = negotiated.ok_or_else(|| engine_fail(EngineError::NotOwner))?;
    if mic_route_proofs.len() > usize::from(crate::constants::AUDIO_MIX_MAX_INPUTS)
        || mic_route_proofs
            .iter()
            .any(|proof| !crate::mic_routes::valid_proof(proof))
    {
        return Err(engine_fail(EngineError::ParamsInvalid(
            "mic-route-proof-invalid".into(),
        )));
    }
    let started = engine
        .start_verified_attempt(config, attempt_id.clone(), connection, mic_route_proofs)
        .await
        .map_err(engine_fail)?;
    to_value(AttemptStartResult {
        started,
        attempt_id,
    })
    .map(Dispatch::Reply)
}

fn handle_hello(
    handshake: &HandshakeConfig,
    params: Option<Value>,
) -> Result<Dispatch, DispatchError> {
    let p: HelloParams = required(params)?;
    if p.protocol != handshake.protocol {
        return Err(DispatchError::application(
            RpcErrorCode::ProtocolUnsupportedVersion,
            format!(
                "unsupported protocol {:?}; this server speaks {:?}",
                p.protocol, handshake.protocol
            ),
        ));
    }
    let result = HelloResult {
        protocol: handshake.protocol.clone(),
        schema_version: handshake.schema_version.clone(),
        engine_version: handshake.engine_version.clone(),
        instance_id: Some(crate::instance_id()),
        previous_stream: handshake.previous_stream.clone(),
    };
    Ok(Dispatch::Handshake(to_value(result)?))
}

fn handle_subscribe(params: Option<Value>) -> Result<Dispatch, DispatchError> {
    let p: SubscribeEventsParams = optional_or_default(params)?;
    let topics = p.topics.unwrap_or_else(|| EventTopic::ALL.to_vec());
    let result = to_value(crate::messages::SubscribeEventsResult {
        subscribed: topics.clone(),
    })?;
    let status_snapshot = p.snapshot == Some(true) && topics.contains(&EventTopic::Status);
    let authority = p.authority == Some(true);
    if authority && !status_snapshot {
        return Err(invalid_params(
            "authority requires snapshot on a status subscription",
        ));
    }
    Ok(Dispatch::Subscribe {
        result,
        topics,
        status_snapshot,
        authority,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{
        AppliedBitrate, BalancerAlgorithm, BitrateRangeCaps, EncoderCaps, GetCapabilitiesResult,
        InputMode, ListDevicesResult, PlatformCaps, PreviewSessionResult, PreviewTier,
        PreviewTransport, ReloadConfigResult, RequestKeyframeResult, SetBitrateResult, StartResult,
        StopResult, StreamState, SwitchAudioResult, SwitchInputResult, VideoSourceCap,
    };
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Inline mock engine: records calls and returns canned results, with a knob to
    /// force the bitrate-out-of-range failure path.
    #[derive(Default)]
    struct MockEngine {
        starts: AtomicU32,
        stops: AtomicU32,
        max_bitrate_ceiling: Option<u32>,
    }

    #[async_trait]
    impl EngineControl for MockEngine {
        async fn start(&self, _p: StartParams) -> Result<StartResult, EngineError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(StartResult {
                locked_size: None,
                session_id: "sess-1".into(),
                state: StreamState::Starting,
                session_audio: Default::default(),
            })
        }
        async fn stop(&self, _p: Option<StopParams>) -> Result<StopResult, EngineError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(StopResult {
                attempt_id: None,
                outcome: None,
                state: StreamState::Idle,
            })
        }
        async fn reload_config(
            &self,
            p: ReloadConfigParams,
        ) -> Result<ReloadConfigResult, EngineError> {
            Ok(ReloadConfigResult {
                live: None,
                applied: p,
                bitrate_control: None,
                reason: None,
                applies: None,
            })
        }
        async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
            if let Some(ceiling) = self.max_bitrate_ceiling {
                if p.max_bitrate > ceiling {
                    return Err(EngineError::BitrateOutOfRange {
                        min: 500,
                        max: ceiling,
                        got: p.max_bitrate,
                    });
                }
            }
            Ok(SetBitrateResult {
                applied: AppliedBitrate {
                    max_bitrate: p.max_bitrate,
                },
                bitrate_control: None,
                reason: None,
            })
        }
        async fn request_keyframe(&self) -> Result<RequestKeyframeResult, EngineError> {
            Ok(RequestKeyframeResult { applied: true })
        }
        async fn switch_input(
            &self,
            p: SwitchInputParams,
        ) -> Result<SwitchInputResult, EngineError> {
            if p.input_id == "ghost" {
                return Err(EngineError::DeviceNotFound(p.input_id));
            }
            Ok(SwitchInputResult {
                active_input: p.input_id,
                mode: p.mode,
            })
        }
        async fn switch_audio(
            &self,
            p: SwitchAudioParams,
        ) -> Result<SwitchAudioResult, EngineError> {
            if p.audio_input_id == "ghost-audio" {
                return Err(EngineError::AudioDeviceNotFound(p.audio_input_id));
            }
            Ok(SwitchAudioResult {
                active_audio_input: p.audio_input_id,
                mode: p.mode.unwrap_or_default(),
                bound_device: None,
            })
        }
        async fn list_devices(
            &self,
            _p: Option<ListDevicesParams>,
        ) -> Result<ListDevicesResult, EngineError> {
            Ok(ListDevicesResult { devices: vec![] })
        }
        async fn preview_session(
            &self,
            _p: PreviewSessionParams,
        ) -> Result<PreviewSessionResult, EngineError> {
            Ok(PreviewSessionResult {
                session_id: "sess-1".into(),
                tier: PreviewTier::Webcodecs,
                // Exercise the frozen v1 shape, not a live WebCodecs endpoint.
                transport: PreviewTransport::UdsBinary {
                    socket: crate::constants::PREVIEW_SOCKET_PATH.into(),
                },
            })
        }
        async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
            Ok(GetCapabilitiesResult {
                prepare_handle: None,
                audio_mix: None,
                platform: PlatformCaps {
                    supports_h265: true,
                    hardware_accelerated: false,
                    max_resolution: "1920x1080".into(),
                    hardware_kind: None,
                    source: None,
                    converter: None,
                },
                encoder: EncoderCaps {
                    default_codec: None,
                    codecs: vec!["h265".into(), "h264".into()],
                    bitrate_range: BitrateRangeCaps {
                        min: 500,
                        max: 15_000,
                        unit: "kbps".into(),
                    },
                },
                encoders: vec![],
                sources: vec![VideoSourceCap {
                    id: "test".into(),
                    supports_audio: true,
                    supports_resolution_override: true,
                    supports_framerate_override: true,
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
            })
        }
    }

    fn cfg() -> HandshakeConfig {
        HandshakeConfig::default()
    }

    #[tokio::test]
    async fn hello_with_supported_protocol_handshakes() {
        let eng = MockEngine::default();
        let out = handle_method(
            &eng,
            &cfg(),
            false,
            "hello",
            Some(json!({ "protocol": "cerastream-ipc/1", "client": "test/1" })),
        )
        .await
        .unwrap();
        match out {
            Dispatch::Handshake(v) => {
                assert_eq!(v["protocol"], "cerastream-ipc/1");
                assert_eq!(v["schema_version"], crate::constants::SCHEMA_VERSION);
            }
            other => panic!("expected handshake, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hello_with_bad_protocol_is_unsupported_version() {
        let eng = MockEngine::default();
        let err = handle_method(
            &eng,
            &cfg(),
            false,
            "hello",
            Some(json!({ "protocol": "cerastream-ipc/9", "client": "x" })),
        )
        .await
        .unwrap_err();
        match err {
            DispatchError::Application { code, .. } => {
                assert_eq!(code, RpcErrorCode::ProtocolUnsupportedVersion);
            }
            other => panic!("expected application error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pre_handshake_non_hello_is_rejected() {
        let eng = MockEngine::default();
        let err = handle_method(&eng, &cfg(), false, "stop", None)
            .await
            .unwrap_err();
        match err {
            DispatchError::Protocol {
                numeric, data_code, ..
            } => {
                assert_eq!(numeric, INVALID_REQUEST_NUMERIC);
                assert_eq!(data_code, HANDSHAKE_REQUIRED);
            }
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_then_stop_dispatch_to_engine() {
        let eng = MockEngine::default();
        let started = handle_method(
            &eng,
            &cfg(),
            true,
            "start",
            Some(json!({
                "pipeline": "h264_camlink_1080p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
            })),
        )
        .await
        .unwrap();
        assert!(matches!(started, Dispatch::Reply(v) if v["state"] == "starting"));
        assert_eq!(eng.starts.load(Ordering::SeqCst), 1);

        let stopped = handle_method(&eng, &cfg(), true, "stop", None)
            .await
            .unwrap();
        assert!(matches!(stopped, Dispatch::Reply(v) if v["state"] == "idle"));
        assert_eq!(eng.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn positional_start_matches_named_legacy_reply() {
        let named = json!({
            "pipeline": "h264_camlink_1080p",
            "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
            "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
        });
        let positional = json!([named["pipeline"], named["srt"], named["bitrate"]]);
        let engine = MockEngine::default();
        let Dispatch::Reply(named_reply) =
            handle_method(&engine, &cfg(), true, "start", Some(named))
                .await
                .unwrap()
        else {
            panic!("named Start did not reply");
        };
        let reply = handle_method(&engine, &cfg(), true, "start", Some(positional)).await;
        assert!(
            matches!(&reply, Ok(Dispatch::Reply(v)) if *v == named_reply),
            "legacy positional Start must return the same reply: {reply:?}"
        );
        assert_eq!(engine.starts.load(Ordering::SeqCst), 2);

        let err = handle_method(&engine, &cfg(), true, "start", Some(json!([])))
            .await
            .unwrap_err();
        let wire = serde_json::to_value(err.into_response(None)).unwrap();
        assert_eq!(
            wire["error"]["message"],
            "invalid length 0, expected struct StartParams with 15 elements"
        );
    }

    #[test]
    fn orientation_round_trips_all_start_forms_without_changing_legacy_bytes() {
        use crate::start_attempt::{StartRequest, VerifiedStartRequest};
        let mut named = json!({
            "pipeline":"auto", "srt":{"host":"relay","port":8890,"latency_ms":2000},
            "bitrate":{"min_bitrate":500,"max_bitrate":6000}
        });
        let decode = |v| serde_json::from_value::<StartParams>(v).unwrap();
        let legacy = decode(named.clone());
        let bytes = serde_json::to_vec(&legacy).unwrap();
        assert!(!serde_json::to_value(&legacy)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("source_orientation"));
        let mut positional = vec![
            named["pipeline"].clone(),
            named["srt"].clone(),
            named["bitrate"].clone(),
        ];
        assert_eq!(
            serde_json::to_vec(&decode(json!(positional))).unwrap(),
            bytes
        );
        positional.resize(14, Value::Null);
        positional.push(json!("portrait"));
        named["source_orientation"] = json!("portrait");
        let portrait = decode(named.clone());
        assert_eq!(
            serde_json::to_value(&portrait).unwrap()["source_orientation"],
            "portrait"
        );
        assert_eq!(decode(json!(positional)), portrait);
        named["attempt_id"] = json!("6a1b2c3d-4e5f-4a7b-8c9d-0e1f2a3b4c5d");
        assert_eq!(
            serde_json::from_value::<StartRequest>(named.clone())
                .unwrap()
                .config,
            portrait
        );
        named["mic_route_proofs"] = json!([]);
        assert_eq!(
            serde_json::from_value::<VerifiedStartRequest>(named.clone())
                .unwrap()
                .config,
            portrait
        );
        named["source_orientation"] = json!("sideways");
        assert!(serde_json::from_value::<StartParams>(named).is_err());
    }

    #[tokio::test]
    async fn null_attempt_id_never_dispatches_an_unscoped_start() {
        let eng = MockEngine::default();
        let result = handle_method(
            &eng,
            &cfg(),
            true,
            "start",
            Some(json!({
                "pipeline": "h264_camlink_1080p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 },
                "attempt_id": null
            })),
        )
        .await;
        assert!(matches!(
            result,
            Err(DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            })
        ));
        assert_eq!(eng.starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn set_bitrate_acks_and_clamps_via_engine() {
        let eng = MockEngine {
            max_bitrate_ceiling: Some(8000),
            ..Default::default()
        };
        let ok = handle_method(
            &eng,
            &cfg(),
            true,
            "set-bitrate",
            Some(json!({ "max_bitrate": 6000 })),
        )
        .await
        .unwrap();
        assert!(matches!(ok, Dispatch::Reply(v) if v["applied"]["max_bitrate"] == 6000));

        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "set-bitrate",
            Some(json!({ "max_bitrate": 99000 })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::BitrateOutOfRange,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn invalid_params_are_rejected_before_engine() {
        let eng = MockEngine::default();
        // max_bitrate must be an int >= 1; a string fails schema deserialization.
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "set-bitrate",
            Some(json!({ "max_bitrate": "lots" })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn start_rejects_zero_srt_port() {
        let eng = MockEngine::default();
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "start",
            Some(json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 0, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
            })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            }
        ));
        assert_eq!(
            eng.starts.load(Ordering::SeqCst),
            0,
            "guard runs before engine"
        );
    }

    #[tokio::test]
    async fn start_rejects_invalid_bitrate_range() {
        let eng = MockEngine::default();
        // min > max
        let inverted = handle_method(
            &eng,
            &cfg(),
            true,
            "start",
            Some(json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 6000, "max_bitrate": 500 }
            })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            inverted,
            DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            }
        ));
        // either bound zero
        let zero = handle_method(
            &eng,
            &cfg(),
            true,
            "start",
            Some(json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 0, "max_bitrate": 6000 }
            })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            zero,
            DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            }
        ));
        assert_eq!(
            eng.starts.load(Ordering::SeqCst),
            0,
            "guard runs before engine"
        );
    }

    #[tokio::test]
    async fn reload_config_rejects_delay_over_max() {
        let eng = MockEngine::default();
        let over = crate::constants::AUDIO_DELAY_MAX_MS + 1;
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "reload-config",
            Some(json!({ "audio": { "delay_ms": over } })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::ParamsInvalid,
                ..
            }
        ));
        // a delay at the clamp bound is still accepted (valid input unchanged).
        let ok = handle_method(
            &eng,
            &cfg(),
            true,
            "reload-config",
            Some(json!({ "audio": { "delay_ms": crate::constants::AUDIO_DELAY_MAX_MS } })),
        )
        .await
        .unwrap();
        assert!(matches!(ok, Dispatch::Reply(_)));
    }

    /// A `reload-config` bitrate block reached the engine unvalidated: `start`
    /// guarded its bounds but the live-reload path guarded only the audio delay.
    /// Only the structurally-decidable half belongs here — the pair a PARTIAL
    /// update would complete to is the engine's to resolve.
    #[tokio::test]
    async fn reload_config_rejects_a_structurally_unusable_bitrate_update() {
        let eng = MockEngine::default();
        for bad in [
            json!({ "bitrate": { "min_bitrate": 0 } }),
            json!({ "bitrate": { "max_bitrate": 0 } }),
            json!({ "bitrate": { "min_bitrate": 6000, "max_bitrate": 500 } }),
        ] {
            let err = handle_method(&eng, &cfg(), true, "reload-config", Some(bad.clone()))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    DispatchError::Application {
                        code: RpcErrorCode::ParamsInvalid,
                        ..
                    }
                ),
                "{bad} must be rejected"
            );
        }
        for good in [
            json!({ "bitrate": { "min_bitrate": 500 } }),
            json!({ "bitrate": { "max_bitrate": 9000 } }),
            json!({ "bitrate": { "min_bitrate": 500, "max_bitrate": 500 } }),
        ] {
            let ok = handle_method(&eng, &cfg(), true, "reload-config", Some(good.clone()))
                .await
                .unwrap();
            assert!(matches!(ok, Dispatch::Reply(_)), "{good} must be accepted");
        }
    }

    #[tokio::test]
    async fn unknown_input_maps_to_device_not_found() {
        let eng = MockEngine::default();
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "switch-input",
            Some(json!({ "input_id": "ghost" })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::DeviceNotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn capture_guard_leaves_device_interpretation_to_the_backend() {
        let eng = MockEngine::default();
        let start = |audio: Value| {
            json!({
                "pipeline": "h264_camlink_1080p",
                "srt": {"host":"relay","port":8890,"latency_ms":2000},
                "bitrate": {"min_bitrate":500,"max_bitrate":6000},
                "audio":audio
            })
        };
        for (method, params) in [
            ("start", start(json!({"device":"file:example"}))),
            (
                "start",
                start(json!({"inputs":[{"input_id":"tee:example","tracks":[1]}]})),
            ),
            (
                "start",
                start(
                    json!({"inputs":[{"input_id":"source","device":"plug:{invalid}","tracks":[1]}]}),
                ),
            ),
            (
                "switch-audio",
                json!({"audio_input_id":"hw:'bad'","input_id":"source"}),
            ),
            (
                "reload-config",
                json!({"audio":{"meter_device":"hw:1,DEV={bad}"}}),
            ),
            (
                "set-meter-targets",
                json!({"targets":[{"device":"tee","input_id":"mic"}]}),
            ),
        ] {
            let reply = handle_method(&eng, &cfg(), true, method, Some(params.clone())).await;
            // The mock never opens a device. The graph property tests check
            // which of these spellings ALSA may receive.
            match method {
                "start" => {
                    assert!(matches!(reply, Ok(Dispatch::Reply(v)) if v["state"] == "starting"))
                }
                "switch-audio" => assert!(
                    matches!(reply, Ok(Dispatch::Reply(v)) if v["active_audio_input"] == params["audio_input_id"])
                ),
                "reload-config" => {
                    assert!(matches!(reply, Ok(Dispatch::Reply(v)) if v["applied"] == params))
                }
                "set-meter-targets" => assert_eq!(
                    application_error(reply.unwrap_err()).1,
                    "internal engine error: set-meter-targets is not supported by this engine"
                ),
                _ => unreachable!(),
            }
        }
        assert_eq!(eng.starts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn unknown_audio_maps_to_audio_device_not_found() {
        let eng = MockEngine::default();
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "switch-audio",
            Some(json!({ "audio_input_id": "ghost-audio" })),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Application {
                code: RpcErrorCode::AudioDeviceNotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn switch_audio_echoes_active_audio_input() {
        let eng = MockEngine::default();
        let out = handle_method(
            &eng,
            &cfg(),
            true,
            "switch-audio",
            Some(json!({ "audio_input_id": "audio1", "mode": "auto" })),
        )
        .await
        .unwrap();
        assert!(matches!(out, Dispatch::Reply(v)
            if v["active_audio_input"] == "audio1" && v["mode"] == "auto"));
    }

    fn meter_targets(count: u8) -> Value {
        let targets: Vec<Value> = (0..count)
            .map(|i| json!({ "input_id": format!("in{i}"), "device": format!("hw:{i}") }))
            .collect();
        json!({ "targets": targets })
    }

    fn application_error(err: DispatchError) -> (RpcErrorCode, String) {
        match err {
            DispatchError::Application { code, message, .. } => (code, message),
            DispatchError::Protocol { message, .. } => panic!("protocol error: {message}"),
        }
    }

    #[tokio::test]
    async fn meter_targets_up_to_the_mix_input_limit_pass_and_more_are_refused() {
        let eng = MockEngine::default();
        let max = crate::constants::AUDIO_MIX_MAX_INPUTS;
        // This mock keeps the default method, so passing validation reaches its refusal.
        for count in [0, max] {
            let err = handle_method(
                &eng,
                &cfg(),
                true,
                "set-meter-targets",
                Some(meter_targets(count)),
            )
            .await
            .unwrap_err();
            assert_eq!(
                application_error(err),
                (
                    RpcErrorCode::Internal,
                    "internal engine error: set-meter-targets is not supported by this engine"
                        .to_owned()
                ),
                "{count} targets must reach the engine"
            );
        }
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "set-meter-targets",
            Some(meter_targets(max + 1)),
        )
        .await
        .unwrap_err();
        let (code, message) = application_error(err);
        assert_eq!(code, RpcErrorCode::ParamsInvalid);
        assert!(message.starts_with("meter-targets-too-many"), "{message}");
    }

    #[tokio::test]
    async fn duplicate_meter_target_ids_are_refused_before_the_engine() {
        let eng = MockEngine::default();
        let err = handle_method(
            &eng,
            &cfg(),
            true,
            "set-meter-targets",
            Some(json!({ "targets": [
                { "input_id": "source", "device": "hw:CARD=HDMI" },
                { "input_id": "source", "device": "hw:CARD=USB" }
            ] })),
        )
        .await
        .unwrap_err();
        let (code, message) = application_error(err);
        assert_eq!(code, RpcErrorCode::ParamsInvalid);
        assert!(
            message.starts_with("meter-targets-duplicate-input"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn get_audio_mix_without_engine_support_is_unsupported_never_inactive() {
        let eng = MockEngine::default();
        let err = handle_method(&eng, &cfg(), true, "get-audio-mix", None)
            .await
            .unwrap_err();
        assert_eq!(
            application_error(err),
            (
                RpcErrorCode::Internal,
                "internal engine error: get-audio-mix is not supported by this engine".to_owned()
            )
        );
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let eng = MockEngine::default();
        let err = handle_method(&eng, &cfg(), true, "teleport", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Protocol {
                data_code: METHOD_NOT_FOUND,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn get_capabilities_replies_with_platform_encoder_sources() {
        let eng = MockEngine::default();
        let out = handle_method(&eng, &cfg(), true, "get-capabilities", None)
            .await
            .unwrap();
        match out {
            Dispatch::Reply(v) => {
                assert!(v["platform"].is_object());
                assert!(v["encoder"].is_object());
                assert!(v["sources"].is_array());
                assert_eq!(v["platform"]["max_resolution"], "1920x1080");
                assert_eq!(v["encoder"]["bitrate_range"]["unit"], "kbps");
                assert_eq!(v["sources"][0]["id"], "test");
            }
            other => panic!("expected reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_defaults_to_all_topics() {
        let eng = MockEngine::default();
        let out = handle_method(&eng, &cfg(), true, "subscribe-events", None)
            .await
            .unwrap();
        match out {
            Dispatch::Subscribe { topics, result, .. } => {
                assert_eq!(topics, EventTopic::ALL.to_vec());
                assert_eq!(
                    result["subscribed"].as_array().unwrap().len(),
                    EventTopic::ALL.len()
                );
            }
            other => panic!("expected subscribe, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_honors_explicit_topics() {
        let eng = MockEngine::default();
        let out = handle_method(
            &eng,
            &cfg(),
            true,
            "subscribe-events",
            Some(json!({ "topics": ["status", "error"] })),
        )
        .await
        .unwrap();
        match out {
            Dispatch::Subscribe { topics, .. } => {
                assert_eq!(topics, vec![EventTopic::Status, EventTopic::Error]);
            }
            other => panic!("expected subscribe, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn reload_config_round_trips_applied() {
        let eng = MockEngine::default();
        let out = handle_method(
            &eng,
            &cfg(),
            true,
            "reload-config",
            Some(json!({ "bitrate": { "max_bitrate": 8000, "balancer": "aimd" } })),
        )
        .await
        .unwrap();
        match out {
            Dispatch::Reply(v) => {
                assert_eq!(v["applied"]["bitrate"]["max_bitrate"], 8000);
                assert_eq!(v["applied"]["bitrate"]["balancer"], "aimd");
            }
            other => panic!("expected reply, got {other:?}"),
        }
        // sanity: balancer enum value parsed
        let _ = BalancerAlgorithm::Aimd;
        let _ = InputMode::Manual;
    }
}
