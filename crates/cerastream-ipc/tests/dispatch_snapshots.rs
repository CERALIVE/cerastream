//! Characterization snapshots of the full request→response dispatch surface
//! (ADR-0002 §6). This is a GREEN-FIRST characterization test (device-quality
//! wave 2, todo 5a): it pins the CURRENT wire behavior of every RPC method in
//! `dispatch.rs` — the success reply and each typed error case — as committed
//! golden fixtures under `tests/fixtures/dispatch/`, so the Wave-E engine/builder
//! refactor can prove zero behavior regression against byte-exact anchors.
//!
//! It drives the real [`handle_method`] against a scripted mock engine and turns
//! each outcome into the exact JSON-RPC wire envelope a client would receive
//! (`Response` for a success, `ErrorResponse` for a failure), pairing it with the
//! request that produced it. Fixtures are committed and COMPARED, not regenerated
//! on every run: a change to the dispatch path (or an error message) makes the
//! matching snapshot mismatch and the test FAIL with a line diff. Regenerate
//! deliberately with `UPDATE_FIXTURES=1 cargo test -p cerastream-ipc`.
//!
//! Handshake values (`engine_version`) are pinned to a FIXED [`HandshakeConfig`]
//! so a workspace CalVer bump never silently rewrites the `hello` fixture.
//!
//! NOTE: the `-32700` parse error and oversized-line framing failures are a
//! server-layer concern (they never reach `handle_method`); they are
//! characterized in `tests/concurrency.rs`, not here.

use std::fs;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{json, Value};

use cerastream_ipc::config_change::{AckChangeReceiptResult, ChangeReceipt, ChangeReceiptKey};
use cerastream_ipc::dispatch::{handle_method, Dispatch, HandshakeConfig};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    AppliedBitrate, AudioMixState, BitrateRangeCaps, ChangeConfigParams, ChangeConfigResult,
    ConfigChangePhase, EdidProfile, EdidSettleOutcome, EncoderCaps, GetAudioMixResult,
    GetCapabilitiesResult, ListDevicesParams, ListDevicesResult, PlatformCaps, PlatformConverter,
    PreviewSessionParams, PreviewSessionResult, PreviewTier, PreviewTransport, ReloadConfigParams,
    ReloadConfigResult, SetBitrateParams, SetBitrateResult, SetEdidProfileParams,
    SetEdidProfileResult, SetMeterTargetsParams, SetMeterTargetsResult, StartParams, StartResult,
    StopParams, StopResult, StreamState, SwitchAudioParams, SwitchAudioResult, SwitchInputParams,
    SwitchInputResult, VideoSourceCap,
};
use cerastream_ipc::protocol::{ErrorResponse, RequestId, Response};
use cerastream_ipc::start_attempt::FencePrepare;

// --- scripted mock engine ---------------------------------------------------

/// A mock [`EngineControl`] whose methods return a canned success unless the
/// matching `*_err` slot is armed, in which case they return that typed
/// [`EngineError`]. This lets one test drive both the success path and every
/// engine-originated typed error through the real dispatcher.
#[derive(Default)]
struct ScriptedEngine {
    start_err: Option<EngineError>,
    stop_err: Option<EngineError>,
    reload_err: Option<EngineError>,
    set_bitrate_err: Option<EngineError>,
    switch_input_err: Option<EngineError>,
    switch_audio_err: Option<EngineError>,
    change_config_err: Option<EngineError>,
    list_devices_err: Option<EngineError>,
    preview_err: Option<EngineError>,
    get_caps_err: Option<EngineError>,
    set_edid_profile_err: Option<EngineError>,
    get_audio_mix_err: Option<EngineError>,
}

#[async_trait]
impl EngineControl for ScriptedEngine {
    fn fence_prepare(&self, key: FencePrepare) -> Result<(), EngineError> {
        if key.prepare_handle.0.get() == 1 {
            Ok(())
        } else {
            Err(EngineError::NotOwner)
        }
    }

    async fn start(&self, _p: StartParams) -> Result<StartResult, EngineError> {
        if let Some(e) = self.start_err.clone() {
            return Err(e);
        }
        Ok(StartResult {
            locked_size: None,
            session_id: "cs-1".into(),
            state: StreamState::Streaming,
            session_audio: Default::default(),
        })
    }
    async fn stop(&self, _p: Option<StopParams>) -> Result<StopResult, EngineError> {
        if let Some(e) = self.stop_err.clone() {
            return Err(e);
        }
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
        if let Some(e) = self.reload_err.clone() {
            return Err(e);
        }
        Ok(ReloadConfigResult {
            live: None,
            applied: p,
            bitrate_control: None,
            reason: None,
            applies: None,
        })
    }
    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        if let Some(e) = self.set_bitrate_err.clone() {
            return Err(e);
        }
        Ok(SetBitrateResult {
            applied: AppliedBitrate {
                max_bitrate: p.max_bitrate,
            },
            bitrate_control: None,
            reason: None,
        })
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        if let Some(e) = self.switch_input_err.clone() {
            return Err(e);
        }
        Ok(SwitchInputResult {
            active_input: p.input_id,
            mode: p.mode,
        })
    }
    async fn set_edid_profile(
        &self,
        p: SetEdidProfileParams,
    ) -> Result<SetEdidProfileResult, EngineError> {
        if let Some(e) = self.set_edid_profile_err.clone() {
            return Err(e);
        }
        Ok(SetEdidProfileResult {
            profile: p.profile,
            previous: EdidProfile::Full,
            applied: true,
            settle: EdidSettleOutcome::Relocked,
            devices: Vec::new(),
        })
    }
    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        if let Some(e) = self.switch_audio_err.clone() {
            return Err(e);
        }
        // A re-bind keeps the leg's own id and names the device it now captures.
        let (active_audio_input, bound_device) = match p.input_id {
            Some(leg) => (leg, Some(p.audio_input_id)),
            None => (p.audio_input_id, None),
        };
        Ok(SwitchAudioResult {
            active_audio_input,
            mode: p.mode.unwrap_or_default(),
            bound_device,
        })
    }
    async fn set_meter_targets(
        &self,
        p: SetMeterTargetsParams,
    ) -> Result<SetMeterTargetsResult, EngineError> {
        Ok(SetMeterTargetsResult { targets: p.targets })
    }
    async fn get_audio_mix(&self) -> Result<GetAudioMixResult, EngineError> {
        if let Some(e) = self.get_audio_mix_err.clone() {
            return Err(e);
        }
        Ok(GetAudioMixResult {
            session_seq: 3,
            inputs: vec![AudioMixState {
                input_id: "source".into(),
                gain_db: -3.0,
                mute: false,
                delay_ms: 120,
                bound_device: Some("hw:CARD=HDMI".into()),
                tracks: Some(vec![1]),
            }],
        })
    }
    async fn change_config(
        &self,
        _p: ChangeConfigParams,
    ) -> Result<ChangeConfigResult, EngineError> {
        if let Some(e) = self.change_config_err.clone() {
            return Err(e);
        }
        Ok(ChangeConfigResult {
            locked_size: None,
            attempt_id: "cc-1".into(),
            phase: ConfigChangePhase::Applied,
            state: StreamState::Streaming,
            reason: None,
        })
    }
    async fn list_devices(
        &self,
        _p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        if let Some(e) = self.list_devices_err.clone() {
            return Err(e);
        }
        Ok(ListDevicesResult { devices: vec![] })
    }
    async fn preview_session(
        &self,
        _p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        if let Some(e) = self.preview_err.clone() {
            return Err(e);
        }
        Ok(PreviewSessionResult {
            session_id: "cs-1".into(),
            tier: PreviewTier::Webrtc,
            transport: PreviewTransport::Webrtc { sdp: None },
        })
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        if let Some(e) = self.get_caps_err.clone() {
            return Err(e);
        }
        Ok(GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: true,
                hardware_accelerated: true,
                max_resolution: "1920x1080".into(),
                hardware_kind: Some("rk3588".into()),
                source: Some("detected".into()),
                converter: Some(PlatformConverter::Librga),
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
                id: "hdmi".into(),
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
            pixel_paths: Some(cerastream_ipc::messages::PixelPaths::SiliconOnly),
        })
    }
    async fn get_change_receipt(&self, _k: ChangeReceiptKey) -> Result<ChangeReceipt, EngineError> {
        Ok(ChangeReceipt::Settled {
            locked_size: None,
            phase: ConfigChangePhase::Applied,
            reason: None,
        })
    }
    async fn ack_change_receipt(
        &self,
        _k: ChangeReceiptKey,
    ) -> Result<AckChangeReceiptResult, EngineError> {
        Ok(AckChangeReceiptResult { retired: true })
    }
}

// --- snapshot harness -------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dispatch")
}

/// A FIXED handshake so the `hello` reply's `engine_version` never drifts with a
/// workspace CalVer bump. `protocol`/`schema_version` are already the crate
/// constants (deterministic).
fn handshake() -> HandshakeConfig {
    HandshakeConfig {
        protocol: cerastream_ipc::constants::PROTOCOL_VERSION.to_owned(),
        schema_version: cerastream_ipc::constants::SCHEMA_VERSION.to_owned(),
        engine_version: "2026.6.0".to_owned(),
        previous_stream: None,
    }
}

/// One characterization case: a method call and the engine configured to answer it.
struct Case {
    /// Fixture file stem (`<name>.json`).
    name: &'static str,
    handshaked: bool,
    method: &'static str,
    params: Option<Value>,
    engine: ScriptedEngine,
}

impl Case {
    fn ok(name: &'static str, method: &'static str, params: Value) -> Self {
        Self {
            name,
            handshaked: true,
            method,
            params: Some(params),
            engine: ScriptedEngine::default(),
        }
    }

    fn ok_no_params(name: &'static str, method: &'static str) -> Self {
        Self {
            name,
            handshaked: true,
            method,
            params: None,
            engine: ScriptedEngine::default(),
        }
    }

    fn pre_handshake(name: &'static str, method: &'static str, params: Option<Value>) -> Self {
        Self {
            name,
            handshaked: false,
            method,
            params,
            engine: ScriptedEngine::default(),
        }
    }

    fn with_engine(mut self, f: impl FnOnce(&mut ScriptedEngine)) -> Self {
        f(&mut self.engine);
        self
    }
}

/// Build the request+response wire envelope pair and return it as pretty JSON.
async fn render(case: &Case) -> String {
    let id = RequestId::Number(1);
    let request = {
        let mut req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": case.method,
        });
        if let Some(p) = &case.params {
            req["params"] = p.clone();
        }
        req
    };

    let outcome = handle_method(
        &case.engine,
        &handshake(),
        case.handshaked,
        case.method,
        case.params.clone(),
    )
    .await;

    let fixture = match outcome {
        Ok(dispatch) => {
            let result = match dispatch {
                Dispatch::Reply(v) => v,
                Dispatch::Handshake(mut v) => {
                    let id: uuid::Uuid = serde_json::from_value(v["instance_id"].clone()).unwrap();
                    assert_eq!(id.get_version_num(), 4);
                    // Keep wire shape and UUID validity under test, not the random value.
                    v["instance_id"] = json!("f40cf49d-8284-4fab-b1b5-91e11b77432b");
                    v
                }
                Dispatch::Subscribe { result, .. } => result,
            };
            let response = Response::new(id, result);
            json!({
                "request": request,
                "response": serde_json::to_value(&response).unwrap(),
            })
        }
        Err(err) => {
            let response: ErrorResponse = err.into_response(Some(id));
            json!({
                "request": request,
                "error": serde_json::to_value(&response).unwrap(),
            })
        }
    };

    format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap())
}

/// Compare `actual` to the committed fixture, or (re)write it under
/// `UPDATE_FIXTURES=1`. On mismatch, panics with the first differing line so the
/// diff that a template/dispatch change produces is visible.
fn assert_snapshot(name: &str, actual: &str) {
    let path = fixtures_dir().join(format!("{name}.json"));
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("missing fixture {name}.json — run with UPDATE_FIXTURES=1 to generate")
    });
    if actual != expected {
        let diff = first_diff(&expected, actual);
        panic!("dispatch snapshot mismatch for {name}.json:\n{diff}");
    }
}

/// Report the first differing line between `expected` and `actual`.
fn first_diff(expected: &str, actual: &str) -> String {
    for (i, (e, a)) in expected.lines().zip(actual.lines()).enumerate() {
        if e != a {
            return format!("  line {}:\n  - expected: {e}\n  + actual:   {a}", i + 1);
        }
    }
    format!(
        "  line count differs: expected {} lines, actual {} lines",
        expected.lines().count(),
        actual.lines().count()
    )
}

// --- the enumerated case set ------------------------------------------------

fn start_params() -> Value {
    json!({
        "pipeline": "h264_camlink_1080p",
        "srt": { "host": "relay.example.com", "port": 8890, "latency_ms": 2000 },
        "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
    })
}

const RECEIPT_INSTANCE: &str = "3f2a6c1e-8d4b-4e9a-9c1f-0b7d5e6a2c48";
const RECEIPT_STREAM: &str = "6a1b2c3d-4e5f-4a7b-8c9d-0e1f2a3b4c5d";

fn receipt_key() -> Value {
    json!({
        "instance_id": RECEIPT_INSTANCE,
        "stream_id": RECEIPT_STREAM,
        "attempt_id": "apply-1"
    })
}

/// Every characterization case: for each method, the success reply plus every
/// typed error it can produce through the dispatcher — dispatch-layer param
/// rejects AND engine-originated typed errors — plus the two protocol-tier
/// diagnostics (`handshake_required`, `method_not_found`). The set covers all
/// nine Tier-1 [`RpcErrorCode`] variants and both reserved-range protocol codes.
fn cases() -> Vec<Case> {
    vec![
        // ---- hello ----
        Case::pre_handshake(
            "hello.success",
            "hello",
            Some(json!({ "protocol": "cerastream-ipc/1", "client": "itest/1" })),
        ),
        Case::pre_handshake(
            "hello.error.unsupported_version",
            "hello",
            Some(json!({ "protocol": "cerastream-ipc/9", "client": "itest/1" })),
        ),
        Case::pre_handshake("hello.error.params_missing", "hello", None),
        // ---- protocol-tier diagnostics ----
        Case::pre_handshake("protocol.error.handshake_required", "stop", None),
        Case::ok_no_params("protocol.error.method_not_found", "teleport"),
        Case::ok(
            "fence-prepare.success",
            "fence-prepare",
            json!({"instance_id":RECEIPT_INSTANCE,"prepare_handle":"1"}),
        ),
        Case::ok(
            "fence-prepare.error.not_owner",
            "fence-prepare",
            json!({"instance_id":RECEIPT_INSTANCE,"prepare_handle":"2"}),
        ),
        Case::ok(
            "fence-prepare.error.invalid",
            "fence-prepare",
            json!({"instance_id":RECEIPT_INSTANCE,"prepare_handle":"01"}),
        ),
        Case::pre_handshake(
            "fence-prepare.error.handshake_required",
            "fence-prepare",
            Some(json!({"instance_id":RECEIPT_INSTANCE,"prepare_handle":"1"})),
        ),
        // ---- start ----
        Case::ok("start.success", "start", start_params()),
        Case::ok(
            "start.error.params_zero_port",
            "start",
            json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 0, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
            }),
        ),
        Case::ok(
            "start.error.params_inverted_bitrate",
            "start",
            json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 6000, "max_bitrate": 500 }
            }),
        ),
        Case::ok(
            "start.error.params_zero_bitrate",
            "start",
            json!({
                "pipeline": "p",
                "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
                "bitrate": { "min_bitrate": 0, "max_bitrate": 6000 }
            }),
        ),
        Case::ok("start.error.already_streaming", "start", start_params())
            .with_engine(|e| e.start_err = Some(EngineError::AlreadyStreaming)),
        Case::ok("start.error.engine_params_invalid", "start", start_params()).with_engine(|e| {
            e.start_err = Some(EngineError::ParamsInvalid(
                "unsupported framerate 24 fps".to_string(),
            ))
        }),
        // ---- stop ----
        Case::ok_no_params("stop.success", "stop"),
        Case::ok_no_params("stop.error.not_streaming", "stop")
            .with_engine(|e| e.stop_err = Some(EngineError::NotStreaming)),
        // ---- reload-config ----
        Case::ok(
            "reload-config.success",
            "reload-config",
            json!({ "bitrate": { "max_bitrate": 8000, "balancer": "aimd" } }),
        ),
        Case::ok(
            "reload-config.error.delay_over_max",
            "reload-config",
            json!({ "audio": { "delay_ms": cerastream_ipc::constants::AUDIO_DELAY_MAX_MS + 1 } }),
        ),
        Case::ok(
            "reload-config.error.engine_internal",
            "reload-config",
            json!({ "srt": { "latency_ms": 2000 } }),
        )
        .with_engine(|e| {
            e.reload_err = Some(EngineError::Internal(
                "encoder reconfigure failed".to_string(),
            ))
        }),
        // ---- set-bitrate ----
        Case::ok(
            "set-bitrate.success",
            "set-bitrate",
            json!({ "max_bitrate": 6000 }),
        ),
        Case::ok(
            "set-bitrate.error.params_invalid",
            "set-bitrate",
            json!({ "max_bitrate": "lots" }),
        ),
        Case::ok(
            "set-bitrate.error.out_of_range",
            "set-bitrate",
            json!({ "max_bitrate": 99000 }),
        )
        .with_engine(|e| {
            e.set_bitrate_err = Some(EngineError::BitrateOutOfRange {
                min: 500,
                max: 8000,
                got: 99000,
            })
        }),
        Case::ok(
            "set-bitrate.error.not_streaming",
            "set-bitrate",
            json!({ "max_bitrate": 6000 }),
        )
        .with_engine(|e| e.set_bitrate_err = Some(EngineError::NotStreaming)),
        // ---- switch-input ----
        Case::ok(
            "switch-input.success",
            "switch-input",
            json!({ "input_id": "video0", "mode": "manual" }),
        ),
        Case::ok(
            "switch-input.error.device_not_found",
            "switch-input",
            json!({ "input_id": "ghost" }),
        )
        .with_engine(|e| e.switch_input_err = Some(EngineError::DeviceNotFound("ghost".into()))),
        // ---- switch-audio ----
        Case::ok(
            "switch-audio.success",
            "switch-audio",
            json!({ "audio_input_id": "audio0", "mode": "auto" }),
        ),
        Case::ok(
            "switch-audio.error.audio_device_not_found",
            "switch-audio",
            json!({ "audio_input_id": "ghost-audio" }),
        )
        .with_engine(|e| {
            e.switch_audio_err = Some(EngineError::AudioDeviceNotFound("ghost-audio".into()))
        }),
        // The exact re-bind payloads a live source switch sends while mixing.
        Case::ok(
            "switch-audio.success_rebind_silence",
            "switch-audio",
            json!({ "audio_input_id": "silence", "input_id": "source" }),
        ),
        Case::ok(
            "switch-audio.success_rebind_device",
            "switch-audio",
            json!({ "audio_input_id": "hw:CARD=USB", "input_id": "source" }),
        ),
        // ---- set-meter-targets ----
        Case::ok(
            "set-meter-targets.success",
            "set-meter-targets",
            json!({ "targets": [
                { "input_id": "source", "device": "hw:CARD=HDMI", "backend": "alsa" },
                { "input_id": "hw:CARD=USB", "device": "hw:CARD=USB" }
            ] }),
        ),
        Case::ok(
            "set-meter-targets.error.params_missing_input_id",
            "set-meter-targets",
            json!({ "targets": [{ "device": "hw:CARD=USB" }] }),
        ),
        Case::ok(
            "set-meter-targets.error.too_many",
            "set-meter-targets",
            json!({ "targets": (0..=cerastream_ipc::constants::AUDIO_MIX_MAX_INPUTS)
                .map(|i| json!({ "input_id": format!("hw:{i}"), "device": format!("hw:{i}") }))
                .collect::<Vec<_>>() }),
        ),
        Case::ok(
            "set-meter-targets.error.duplicate_input",
            "set-meter-targets",
            json!({ "targets": [
                { "input_id": "source", "device": "hw:CARD=HDMI" },
                { "input_id": "source", "device": "hw:CARD=USB" }
            ] }),
        ),
        // ---- get-audio-mix ----
        Case::ok_no_params("get-audio-mix.success", "get-audio-mix"),
        Case::ok_no_params("get-audio-mix.error.inactive", "get-audio-mix").with_engine(|e| {
            e.get_audio_mix_err = Some(EngineError::ParamsInvalid(
                "audio-mix-inactive: no audio mix is active".to_string(),
            ))
        }),
        // ---- change-config ----
        Case::ok(
            "change-config.success",
            "change-config",
            json!({ "resolution": "3840x2160", "framerate": 30.0 }),
        ),
        // An empty delta is rejected by the dispatcher itself, BEFORE the engine
        // is reached — the live session must never be restarted for a no-op.
        Case::ok(
            "change-config.error.params_empty_delta",
            "change-config",
            json!({}),
        ),
        Case::ok(
            "change-config.error.not_streaming",
            "change-config",
            json!({ "input_id": "video1" }),
        )
        .with_engine(|e| e.change_config_err = Some(EngineError::NotStreaming)),
        // A full receipt table refuses before the change starts: the capacity code
        // with its additive reason, never an evicted receipt.
        Case::ok(
            "change-config.error.receipt_capacity",
            "change-config",
            json!({
                "stream_id": RECEIPT_STREAM,
                "attempt_id": "apply-2",
                "resolution": "1280x720",
                "receipt": true
            }),
        )
        .with_engine(|e| e.change_config_err = Some(EngineError::ChangeReceiptCapacity)),
        // ---- change receipts (change-receipt) ----
        Case::ok(
            "get-change-receipt.success",
            "get-change-receipt",
            receipt_key(),
        ),
        Case::ok(
            "get-change-receipt.error.params_unknown_field",
            "get-change-receipt",
            json!({
                "instance_id": RECEIPT_INSTANCE,
                "stream_id": RECEIPT_STREAM,
                "attempt_id": "apply-1",
                "phase": "applied"
            }),
        ),
        Case::ok(
            "ack-change-receipt.success",
            "ack-change-receipt",
            receipt_key(),
        ),
        // ---- list-devices ----
        Case::ok(
            "list-devices.success",
            "list-devices",
            json!({ "media_class": "video" }),
        ),
        Case::ok(
            "list-devices.error.engine_internal",
            "list-devices",
            json!({}),
        )
        .with_engine(|e| {
            e.list_devices_err = Some(EngineError::Internal("device monitor down".into()))
        }),
        // ---- subscribe-events ----
        Case::ok_no_params("subscribe-events.success_all", "subscribe-events"),
        Case::ok(
            "subscribe-events.success_explicit",
            "subscribe-events",
            json!({ "topics": ["status", "error"] }),
        ),
        // ---- preview-session ----
        Case::ok(
            "preview-session.success",
            "preview-session",
            json!({ "action": "start", "tier": "webrtc" }),
        ),
        Case::ok(
            "preview-session.error.unsupported_tier",
            "preview-session",
            json!({ "action": "start", "tier": "webcodecs" }),
        )
        .with_engine(|e| {
            e.preview_err = Some(EngineError::PreviewUnsupportedTier(
                "WebCodecs preview uses CeraUI's /preview WebSocket, not the control socket"
                    .to_string(),
            ))
        }),
        // ---- hdmirx.setEdidProfile ----
        Case::ok(
            "hdmirx.setEdidProfile.success",
            "hdmirx.setEdidProfile",
            json!({ "profile": "robust-4k60" }),
        ),
        Case::ok(
            "hdmirx.setEdidProfile.error.capture_active",
            "hdmirx.setEdidProfile",
            json!({ "profile": "robust-4k60" }),
        )
        .with_engine(|e| {
            e.set_edid_profile_err = Some(EngineError::ParamsInvalid(
                "capture-active: the HDMI-RX EDID cannot be switched while a capture leg is \
                 live; stop the stream and any preview, then retry"
                    .to_string(),
            ))
        }),
        // ---- get-capabilities ----
        Case::ok_no_params("get-capabilities.success", "get-capabilities"),
        Case::ok_no_params("get-capabilities.error.engine_internal", "get-capabilities")
            .with_engine(|e| {
                e.get_caps_err = Some(EngineError::Internal("HAL probe failed".into()))
            }),
    ]
}

#[tokio::test]
async fn dispatch_request_response_snapshots_match_committed_fixtures() {
    for case in cases() {
        let rendered = render(&case).await;
        assert_snapshot(case.name, &rendered);
    }
}

/// The case set must cover every RPC method in `dispatch.rs`, every Tier-1
/// [`RpcErrorCode`], and both reserved-range protocol diagnostics — asserted from
/// the enumerated cases, not hand-counted, so a new method/code that is not
/// snapshotted fails the guard.
#[test]
fn dispatch_case_set_covers_every_method_and_error_code() {
    let cases = cases();
    let names: Vec<&str> = cases.iter().map(|c| c.name).collect();

    // Every dispatch method has at least a success snapshot.
    for method in [
        "hello",
        "start",
        "stop",
        "reload-config",
        "set-bitrate",
        "switch-input",
        "switch-audio",
        "change-config",
        "list-devices",
        "subscribe-events",
        "preview-session",
        "get-capabilities",
        "hdmirx.setEdidProfile",
        "set-meter-targets",
        "get-audio-mix",
        "get-change-receipt",
        "ack-change-receipt",
        "fence-prepare",
    ] {
        assert!(
            names
                .iter()
                .any(|n| n.starts_with(&format!("{method}.success"))),
            "method {method} is missing a success snapshot"
        );
    }

    // Every Tier-1 RpcErrorCode string appears in at least one error snapshot
    // (proven by rendering the case and inspecting its wire data.code).
    let error_codes = [
        "cerastream.protocol.unsupported_version",
        "cerastream.params.invalid",
        "cerastream.state.not_streaming",
        "cerastream.state.already_streaming",
        "cerastream.state.not_owner",
        "cerastream.device.not_found",
        "cerastream.audio.device_not_found",
        "cerastream.bitrate.out_of_range",
        "cerastream.preview.unsupported_tier",
        "cerastream.internal",
        // reserved-range protocol diagnostics
        "cerastream.protocol.handshake_required",
        "cerastream.protocol.method_not_found",
    ];
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for case in &cases {
        let rendered = rt.block_on(render(case));
        let v: Value = serde_json::from_str(&rendered).unwrap();
        if let Some(code) = v
            .get("error")
            .and_then(|e| e.get("error"))
            .and_then(|e| e.get("data"))
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
        {
            seen.insert(code.to_string());
        }
    }
    for code in error_codes {
        assert!(
            seen.contains(code),
            "no error snapshot exercises the wire code {code}"
        );
    }

    // The corpus size is asserted so a dropped snapshot is caught, not silently lost.
    assert_eq!(
        cases.len(),
        53,
        "dispatch characterization corpus size drifted"
    );
}
