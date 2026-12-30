//! Cross-language conformance fixtures (ADR-0002 / schema.md).
//!
//! This test is the single source of the shared corpus: it serializes a canonical
//! sample of every v1 message (params + result), the `hello` handshake, all
//! events, and the three envelope shapes, writing each to
//! `crates/cerastream-ipc/tests/fixtures/ipc/` plus a `manifest.json` index.
//!
//! Cross-conformance is proven in **both** directions over the same bytes:
//!   * Rust → here: every fixture round-trips (serialize, read back, deserialize
//!     into the typed value, and re-serialize stably).
//!   * CeraUI's `packages/cerastream` syncs this corpus. Its `ipc-conformance.test.ts`
//!     parses each fixture with the Zod mirror and re-encodes it stably.
//!
//! Output is deterministic (struct field order; pretty-printed) so re-running on a
//! clean tree produces no diff — the emitted files are the committed fixtures.

use std::fs;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use cerastream_ipc::constants::{
    AUDIO_SILENCE_INPUT_ID, AUDIO_SILENT_SOURCE_INPUT_ID, AUDIO_SOURCE_INPUT_ID,
    PREVIEW_SOCKET_PATH, PROTOCOL_VERSION, SCHEMA_VERSION,
};
use cerastream_ipc::error::{
    CaptureCause, EngineError, ProcessErrorCode, ProcessErrorSource, RpcErrorCode,
};
use cerastream_ipc::events::{
    ActiveEncode, ActiveSourceMode, AudioInputLevel, AudioInputMeterState, CaptureState,
    CaptureStatus, CaptureSuspension, CaptureTransition, DegradedInput, DeviceChange, Event,
    EventEnvelope, FailoverRatePolicy, MeterInputState, MeterOwner, MeterSourceIdentity,
    PreviewEncoderRealized, RetimeCounters, StopOutcome, StopSettlement, SuspensionKind,
    TransitionKind,
};
use cerastream_ipc::events::{AuthorityView, StopCause, StreamEnd};
use cerastream_ipc::messages::{
    AppliedBitrate, AudioBackendWire, AudioBackendsCaps, AudioConfig, AudioInputConfig,
    AudioLaunch, AudioMixCaps, AudioMixState, AudioMixUpdate, AudioMode, BalancerAlgorithm,
    BitrateConfig, BitrateControl, BitrateRangeCaps, CaptureCap, CaptureDevice, CaptureDeviceKind,
    ChangeConfigParams, ChangeConfigResult, CompositionConfig, CompositionLayout, CompositionRect,
    ConfigChangePhase, EdidProfile, EdidSettleOutcome, EncoderCapability, EncoderCaps,
    EncoderGateStatus, EncoderGates, EventTopic, GetAudioMixResult, GetCapabilitiesResult,
    HelloParams, HelloResult, InputMode, LatencyRangeCaps, ListDevicesParams, ListDevicesResult,
    MediaClass, MeterTarget, PlatformCaps, PlatformConverter, PreviewAvailability,
    PreviewEncodeFallback, PreviewEncodeMode, PreviewSessionParams, PreviewSessionResult,
    PreviewTier, PreviewTransport, ReloadApplies, ReloadAudioConfig, ReloadBitrate,
    ReloadConfigParams, ReloadConfigResult, RequestKeyframeResult, SessionAudio, SetAudioMixParams,
    SetAudioMixResult, SetBitrateParams, SetBitrateResult, SetEdidProfileParams,
    SetEdidProfileResult, SetMeterTargetsParams, SetMeterTargetsResult, SrtConfig, StartParams,
    StartResult, StopParams, StopResult, StreamState, SubscribeEventsParams, SubscribeEventsResult,
    SwitchAudioParams, SwitchAudioResult, SwitchInputParams, SwitchInputResult, VideoPassthrough,
    VideoSourceCap,
};
use cerastream_ipc::messages::{ReloadLive, TargetedStopOutcome};
use cerastream_ipc::mic_routes::{CheckMicRoutesParams, CheckMicRoutesResult, MicRouteOperation};
use cerastream_ipc::protocol::{ErrorResponse, JsonRpcV2, Request, RequestId, Response};
use cerastream_ipc::session_switch::{
    ListSwitchTargetsResult, SessionSwitchTarget, SessionSwitchTargetKind,
};
use cerastream_ipc::start_attempt::{
    AttemptStartResult, CancelStart, FencePrepare, PrepareHandle, PrepareStartParams,
    PrepareStartResult, StartRequest,
};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ipc")
}

#[test]
fn additive_schema_keeps_the_protocol_major() {
    assert_eq!(PROTOCOL_VERSION, "cerastream-ipc/1");
    assert_eq!(SCHEMA_VERSION, "0.36.0");
}

struct Emitter {
    dir: PathBuf,
    manifest: Vec<Value>,
}

impl Emitter {
    fn new() -> Self {
        let dir = fixtures_dir();
        fs::create_dir_all(&dir).expect("create fixtures/ipc dir");
        Self {
            dir,
            manifest: Vec::new(),
        }
    }

    /// Serialize `value`, write it, prove the round-trip, and record a manifest entry.
    fn emit<T>(&mut self, name: &str, mut entry: Value, value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let file = format!("{name}.json");
        let path = self.dir.join(&file);
        let pretty = serde_json::to_string_pretty(value).expect("serialize fixture");
        fs::write(&path, format!("{pretty}\n")).expect("write fixture");

        // Direction "TS-shaped bytes → Rust": read the file back and reconstruct.
        let raw = fs::read_to_string(&path).expect("read fixture back");
        let decoded: T = serde_json::from_str(&raw).expect("deserialize fixture");
        assert_eq!(
            &decoded, value,
            "fixture {name} failed (de)serialize round-trip"
        );

        // Re-serialization is stable (no field drift between encode passes).
        let from_file: Value = serde_json::from_str(&raw).unwrap();
        let direct: Value = serde_json::to_value(value).unwrap();
        assert_eq!(from_file, direct, "fixture {name} serialize drift");

        entry["name"] = json!(name);
        entry["file"] = json!(file);
        self.manifest.push(entry);
    }

    fn method_params<T>(&mut self, method: &str, value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        self.emit(
            &format!("{method}.params"),
            json!({ "group": "method-params", "method": method }),
            value,
        );
    }

    fn method_result<T>(&mut self, method: &str, value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        self.emit(
            &format!("{method}.result"),
            json!({ "group": "method-result", "method": method }),
            value,
        );
    }

    fn event(&mut self, topic: EventTopic, value: &EventEnvelope) {
        let topic_str = serde_json::to_value(topic).unwrap();
        self.emit(
            &format!("event.{}", topic_str.as_str().unwrap()),
            json!({ "group": "event", "topic": topic_str }),
            value,
        );
    }

    fn envelope<T>(&mut self, name: &str, schema: &str, value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        self.emit(
            name,
            json!({ "group": "envelope", "schema": schema }),
            value,
        );
    }

    fn finish(self) -> usize {
        let count = self.manifest.len();
        let manifest = json!({
            "note": "Generated by crates/cerastream-ipc/tests/conformance.rs — DO NOT EDIT BY HAND.",
            "protocol": PROTOCOL_VERSION,
            "schema_version": SCHEMA_VERSION,
            "fixtures": self.manifest,
        });
        fs::write(
            self.dir.join("manifest.json"),
            format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap()),
        )
        .expect("write manifest");
        count
    }
}

fn sample_start_params() -> StartParams {
    StartParams {
        source_orientation: None,
        orientation_owner: None,
        format_owner: None,
        locked_size: None,
        picture_shape: None,
        pipeline: "h264_camlink_1080p".into(),
        srt: SrtConfig {
            host: "relay.example.com".into(),
            port: 8890,
            streamid: Some("publish/live/cera".into()),
            latency_ms: 2000,
            latency_max_ms: Some(8000),
            reduced_packet_size: Some(false),
            fec: Some("fec,layout:staircase,rows:10,cols:10,arq:onreq".into()),
            receiver_supports_fec: true,
        },
        bitrate: BitrateConfig {
            min_bitrate: 500,
            max_bitrate: 6000,
            balancer: BalancerAlgorithm::Adaptive,
        },
        input_id: Some("video0".into()),
        codec: None,
        resolution: None,
        framerate: None,
        audio: Some(AudioConfig {
            inputs: Some(vec![AudioInputConfig {
                input_id: "embedded".into(),
                tracks: vec![1, 2],
                gain_db: Some(-12.5),
                mute: Some(false),
                delay_ms: Some(250),
                silent: None,
                device: None,
            }]),
            backend: Some(AudioBackendWire::Pipewire),
            mode: Some(AudioMode::Device),
            device: Some("usbaudio".into()),
            codec: Some("opus".into()),
            delay_ms: Some(-120),
        }),
        video_passthrough: Some(VideoPassthrough::Auto),
        input_mode: None,
        composition: Some(CompositionConfig {
            secondary_input_id: "video1".into(),
            layout: CompositionLayout::Custom,
            alpha: Some(0.75),
            rect: Some(CompositionRect {
                x: 0.45,
                y: 0.05,
                width: 0.5,
                height: 0.5,
            }),
        }),
        failover_rate_policy: Some(FailoverRatePolicy::Retime),
    }
}

fn sample_device() -> CaptureDevice {
    CaptureDevice {
        input_id: "video0".into(),
        device_path: "/dev/video0".into(),
        display_name: "Cam Link 4K".into(),
        media_class: MediaClass::Video,
        caps: Some(vec![CaptureCap {
            width: Some(1920),
            height: Some(1080),
            framerate: Some("30/1".into()),
            media_type: Some("video/x-h265".into()),
        }]),
        kind: None,
        modes: None,
        alsa_card_id: None,
        product_name: None,
        transport: None,
        stable_id: None,
        physical_group_id: None,
        hardware_serial: None,
        device_address: None,
    }
}

fn sample_audio_device() -> CaptureDevice {
    CaptureDevice {
        input_id: "audio0".into(),
        device_path: "hw:1,0".into(),
        display_name: "USB Audio Device".into(),
        media_class: MediaClass::Audio,
        caps: None,
        kind: Some(CaptureDeviceKind::Audio),
        modes: None,
        alsa_card_id: Some("Device".into()),
        product_name: None,
        transport: None,
        stable_id: None,
        physical_group_id: None,
        hardware_serial: None,
        device_address: None,
    }
}

fn sample_raw_device() -> CaptureDevice {
    CaptureDevice {
        input_id: "/dev/video9".into(),
        device_path: "/dev/video9".into(),
        display_name: "Monochrome camera".into(),
        kind: Some(CaptureDeviceKind::RawVideo),
        caps: Some(vec![CaptureCap {
            width: Some(340),
            height: Some(340),
            framerate: Some("30/1".into()),
            media_type: Some("video/x-raw".into()),
        }]),
        ..sample_device()
    }
}

fn sample_unknown_device() -> CaptureDevice {
    CaptureDevice {
        input_id: "/dev/video8".into(),
        device_path: "/dev/video8".into(),
        display_name: "Metadata node".into(),
        kind: Some(CaptureDeviceKind::Unknown),
        caps: None,
        ..sample_device()
    }
}

fn emit_events(e: &mut Emitter) {
    // ---- events (full notification envelopes) ----
    e.event(
        EventTopic::Status,
        &EventEnvelope::new(Event::Status {
            stream_id: None,
            vacant: None,
            capture_transition_active: None,
            stop_cause: None,
            last_end: None,
            seq: 1,
            state: StreamState::Streaming,
            streaming: true,
            snapshot: false,
            attempt_id: None,
            stop_settlement: None,
            active_input: Some("video0".into()),
            active_profile: Some("balanced".into()),
            buffering: None,
            spooled_bytes: None,
            data_headroom_bytes: None,
            disk_warning: None,
            active_encode: Some(Box::new(ActiveEncode {
                picture_shape: None,
                tier: None,
                codec: "h265".into(),
                resolution: "1920x1080".into(),
                framerate: 29.97,
                active_input: Some("video0".into()),
                switch_targets: Some(vec![
                    SessionSwitchTarget {
                        input_id: "video0".into(),
                        kind: SessionSwitchTargetKind::Capture,
                        source_width: None,
                        source_height: None,
                        source_framerate: None,
                    },
                    SessionSwitchTarget {
                        input_id: "b".into(),
                        kind: SessionSwitchTargetKind::Synthetic,
                        source_width: None,
                        source_height: None,
                        source_framerate: None,
                    },
                ]),
                decoder: Some("mppvideodec".into()),
                input_codec: Some("h264".into()),
                passthrough: Some(false),
                route_reason: Some("cross-codec".into()),
                gop_probe_outcome: Some("skipped".into()),
                gop_probe_ms: None,
                frames_emitted: Some(1234),
                pipeline_playing: Some(true),
                encoder_restarts: Some(1),
                kernel_faults: Some(4),
                skip_to_live: Some(3),
                capture: None,
            })),
            preview_encoder_realized: Some(PreviewEncoderRealized {
                selected_element: Some("mpph264enc".into()),
                realized_element: "x264enc".into(),
                mode: PreviewEncodeMode::Software,
                fallback_reason: Some(PreviewEncodeFallback::PropertyFailure {
                    property: "rc-mode".into(),
                }),
            }),
            session_audio: SessionAudio::default(),
        }),
    );
    e.event(
        EventTopic::Switch,
        &EventEnvelope::new(Event::Switch {
            seq: 2,
            active_input: "video1".into(),
            mode: InputMode::Auto,
            reason: Some("failover".into()),
            media_class: Some(MediaClass::Video),
        }),
    );
    e.event(
        EventTopic::Device,
        &EventEnvelope::new(Event::Device {
            seq: 3,
            change: DeviceChange::Added,
            device: sample_device(),
        }),
    );
    e.event(
        EventTopic::Bitrate,
        &EventEnvelope::new(Event::Bitrate {
            seq: 4,
            current_bitrate: 4200,
            max_bitrate: 6000,
        }),
    );
    e.event(
        EventTopic::SrtStats,
        &EventEnvelope::new(Event::SrtStats {
            seq: 5,
            rtt_ms: 38.5,
            send_buffer: 1200,
            pkt_loss: 0.01,
        }),
    );
    e.event(
        EventTopic::Error,
        &EventEnvelope::new(Event::Error {
            seq: 6,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some("connection timed out".into()),
            selected: false,
            capture_cause: Some(CaptureCause::NegotiationFailed),
        }),
    );
    e.event(
        EventTopic::Preview,
        &EventEnvelope::new(Event::Preview {
            seq: 7,
            session_id: "sess-1".into(),
            phase: "active".into(),
        }),
    );
    e.event(
        EventTopic::AudioLevel,
        &EventEnvelope::new(Event::AudioLevel {
            seq: 8,
            inputs: vec![AudioInputLevel {
                input_id: "embedded".into(),
                channels: 2,
                rms_db: vec![-14.0, -18.0],
                peak_db: vec![-6.0, -9.0],
            }],
            source: Some(MeterSourceIdentity {
                identity: Some("usb:19f7:0003:SN-A".into()),
                owner: MeterOwner::Sidecar,
            }),
            channels: Some(2),
            rms_db: Some(vec![-14.0, -18.0]),
            peak_db: Some(vec![-6.0, -9.0]),
            floor_db: Some(-1.0e6),
            unavailable: None,
            reason: None,
            input_states: vec![],
        }),
    );
    e.event(
        EventTopic::ConfigChange,
        &EventEnvelope::new(Event::ConfigChange {
            seq: 9,
            attempt_id: "cc-1".into(),
            phase: ConfigChangePhase::Applied,
            reason: None,
        }),
    );
}

fn emit_capture_statuses(e: &mut Emitter) {
    let standby = CaptureStatus {
        state: CaptureState::Standby,
        live_inputs: vec![],
        degraded_inputs: vec![
            DegradedInput {
                input_id: "video0".into(),
                cause: Some(CaptureCause::NoSignal),
            },
            DegradedInput {
                input_id: "video1".into(),
                cause: Some(CaptureCause::DeviceBusy),
            },
        ],
        standby_since_ms: Some(1200),
        network_auto_resume: None,
        suspension: None,
        transition: None,
        active_source: None,
        retime: None,
        failover_rate_policy: FailoverRatePolicy::Retime,
    };
    let suspended = CaptureStatus {
        state: CaptureState::Degraded,
        live_inputs: vec!["video1".into()],
        degraded_inputs: vec![DegradedInput {
            input_id: "video0".into(),
            cause: None,
        }],
        standby_since_ms: None,
        network_auto_resume: None,
        suspension: Some(CaptureSuspension {
            kind: SuspensionKind::CompositionPrimaryAbsent,
            since_ms: 1300,
            resume_attempts: 1,
        }),
        transition: Some(CaptureTransition {
            kind: TransitionKind::Resume,
            since_ms: 1500,
        }),
        active_source: Some(ActiveSourceMode {
            input_id: "video1".into(),
            width: 1920,
            height: 1080,
            framerate: 30.0,
            retimed: true,
            rescaled: true,
        }),
        retime: Some(RetimeCounters {
            input: 60,
            output: 120,
            dropped: 0,
            duplicated: 60,
        }),
        failover_rate_policy: FailoverRatePolicy::Adapt,
    };
    let network = |auto_resume| CaptureStatus {
        degraded_inputs: Vec::new(),
        network_auto_resume: Some(auto_resume),
        ..standby.clone()
    };
    for (name, capture) in [
        ("event.status-capture-network-resumes", network(true)),
        ("event.status-capture-network-ended", network(false)),
        ("event.status-capture-standby", standby),
        ("event.status-capture-suspended", suspended),
    ] {
        let mut encode = ActiveEncode::new("h264".into(), "1920x1080".into(), 60.0);
        encode.capture = Some(capture);
        e.emit(
            name,
            json!({ "group": "event", "topic": "status" }),
            &EventEnvelope::new(Event::Status {
                stream_id: None,
                vacant: None,
                capture_transition_active: None,
                stop_cause: None,
                last_end: None,
                seq: 10,
                state: StreamState::Streaming,
                streaming: true,
                snapshot: false,
                attempt_id: None,
                stop_settlement: None,
                active_input: Some("video1".into()),
                active_profile: None,
                buffering: None,
                spooled_bytes: None,
                data_headroom_bytes: None,
                disk_warning: None,
                active_encode: Some(Box::new(encode)),
                preview_encoder_realized: None,
                session_audio: SessionAudio::default(),
            }),
        );
    }
}

fn session_switch_targets() -> Vec<SessionSwitchTarget> {
    vec![
        SessionSwitchTarget {
            input_id: "a".into(),
            kind: SessionSwitchTargetKind::Synthetic,
            source_width: Some(1920),
            source_height: Some(1080),
            source_framerate: Some(30.0),
        },
        SessionSwitchTarget {
            input_id: "b".into(),
            kind: SessionSwitchTargetKind::Synthetic,
            source_width: None,
            source_height: None,
            source_framerate: None,
        },
    ]
}

#[test]
fn emit_and_round_trip_every_message_event_and_envelope() {
    let mut e = Emitter::new();

    // ---- handshake ----
    e.method_params(
        "hello",
        &HelloParams {
            protocol: PROTOCOL_VERSION.into(),
            client: "ceraui-backend/2026.6.0".into(),
        },
    );
    let hello = HelloResult {
        protocol: PROTOCOL_VERSION.into(),
        schema_version: SCHEMA_VERSION.into(),
        engine_version: "2026.6.0".into(),
        instance_id: Some("f40cf49d-8284-4fab-b1b5-91e11b77432b".parse().unwrap()),
        previous_stream: None,
    };
    e.method_result("hello", &hello);
    e.emit(
        "hello.result-previous-stream",
        json!({ "group": "method-result", "method": "hello" }),
        &HelloResult {
            previous_stream: Some(cerastream_ipc::messages::PreviousStream {
                instance_id: "b44641cc-1709-4c46-a523-154de9f87148".parse().unwrap(),
                stream_id: String::from("08359e22-118b-47cc-860c-8535c31faeed")
                    .try_into()
                    .unwrap(),
                cause: cerastream_ipc::events::StopCause::Operator,
                end: Some(cerastream_ipc::messages::PreviousStreamEnd {
                    outcome: cerastream_ipc::events::StopOutcome::Released,
                    live_ms: 1550,
                }),
            }),
            ..hello
        },
    );

    // ---- 1. start ----
    e.method_params("start", &sample_start_params());
    e.method_result(
        "start",
        &StartResult {
            locked_size: None,
            session_id: "sess-1".into(),
            state: StreamState::Starting,
            session_audio: SessionAudio::default(),
        },
    );

    // ---- 2. stop ----
    e.method_params(
        "stop",
        &StopParams {
            attempt_id: None,
            cause: None,
            reason: Some("user requested".into()),
            discard_change: None,
        },
    );
    e.method_result(
        "stop",
        &StopResult {
            attempt_id: None,
            outcome: None,
            state: StreamState::Idle,
        },
    );

    // ---- 3. reload-config ----
    let reload = ReloadConfigParams {
        live_only: None,
        stream_id: None,
        bitrate: Some(ReloadBitrate {
            min_bitrate: None,
            max_bitrate: Some(8000),
            balancer: Some(BalancerAlgorithm::Aimd),
        }),
        srt: None,
        audio: Some(ReloadAudioConfig {
            backend: Some(AudioBackendWire::Pipewire),
            delay_ms: Some(120),
            delay_ms_signed: None,
            meter_device: None,
        }),
        preview_encode: Some(PreviewEncodeMode::Hardware),
        failover_rate_policy: Some(FailoverRatePolicy::Adapt),
    };
    e.method_params("reload-config", &reload);
    e.method_result(
        "reload-config",
        &ReloadConfigResult {
            live: None,
            applied: reload.clone(),
            bitrate_control: Some(BitrateControl::Encoder),
            reason: None,
            applies: Some(ReloadApplies::NextSession),
        },
    );

    // ---- 4. set-bitrate ----
    e.method_params("set-bitrate", &SetBitrateParams { max_bitrate: 6000 });
    e.method_result(
        "set-bitrate",
        &SetBitrateResult {
            applied: AppliedBitrate { max_bitrate: 6000 },
            bitrate_control: Some(BitrateControl::Encoder),
            reason: None,
        },
    );

    e.method_params("request-keyframe", &serde_json::json!({}));
    e.method_result("request-keyframe", &RequestKeyframeResult { applied: true });
    e.method_params("list-switch-targets", &json!({}));
    e.method_result(
        "list-switch-targets",
        &ListSwitchTargetsResult {
            session_id: Some("session-1".into()),
            active_input: Some("a".into()),
            switch_targets: session_switch_targets(),
        },
    );

    // ---- 4b. hdmirx.setEdidProfile (additive) ----
    e.method_params(
        "hdmirx.setEdidProfile",
        &SetEdidProfileParams {
            profile: EdidProfile::Robust4k60,
        },
    );
    e.method_result(
        "hdmirx.setEdidProfile",
        &SetEdidProfileResult {
            profile: EdidProfile::Robust4k60,
            previous: EdidProfile::Full,
            applied: true,
            settle: EdidSettleOutcome::Relocked,
            devices: vec![sample_device()],
        },
    );

    // ---- 5. switch-input ----
    e.method_params(
        "switch-input",
        &SwitchInputParams {
            input_id: "video0".into(),
            mode: InputMode::Manual,
        },
    );
    e.method_result(
        "switch-input",
        &SwitchInputResult {
            active_input: "video0".into(),
            mode: InputMode::Manual,
        },
    );

    // ---- 5b. switch-audio (additive) ----
    e.method_params(
        "switch-audio",
        &SwitchAudioParams {
            audio_input_id: "audio0".into(),
            mode: Some(InputMode::Manual),
            input_id: None,
        },
    );
    e.method_result(
        "switch-audio",
        &SwitchAudioResult {
            active_audio_input: "audio0".into(),
            mode: InputMode::Manual,
            bound_device: None,
        },
    );

    // ---- 6. list-devices ----
    e.method_params(
        "list-devices",
        &ListDevicesParams {
            media_class: Some(MediaClass::Video),
        },
    );
    e.method_result(
        "list-devices",
        &ListDevicesResult {
            devices: vec![
                sample_device(),
                sample_audio_device(),
                sample_raw_device(),
                sample_unknown_device(),
            ],
        },
    );

    // ---- 7. subscribe-events ----
    emit_subscribe_events(&mut e);

    // ---- 8. preview-session ----
    e.method_params(
        "preview-session",
        &PreviewSessionParams::Start {
            tier: PreviewTier::Webcodecs,
        },
    );
    e.method_result(
        "preview-session",
        &PreviewSessionResult {
            session_id: "sess-1".into(),
            tier: PreviewTier::Webcodecs,
            transport: PreviewTransport::UdsBinary {
                socket: PREVIEW_SOCKET_PATH.into(),
            },
        },
    );

    // ---- 9. get-capabilities (additive) ----
    let prepare_handle = PrepareHandle(std::num::NonZeroU64::MAX);
    let mut capabilities = GetCapabilitiesResult {
        prepare_handle: Some(Some(prepare_handle)),
        audio_mix: Some(AudioMixCaps {
            max_inputs: 4,
            max_tracks: 4,
            gain_db_min: -60.0,
            gain_db_max: 12.0,
            delay_ms_max: 2000,
        }),
        platform: PlatformCaps {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: "1920x1080".into(),
            hardware_kind: Some("rk3588".into()),
            source: Some("detected".into()),
            converter: Some(PlatformConverter::Librga),
        },
        encoder: EncoderCaps {
            default_codec: Some("h265".into()),
            codecs: vec!["h265".into(), "h264".into()],
            bitrate_range: BitrateRangeCaps {
                min: 500,
                max: 50000,
                unit: "kbps".into(),
            },
        },
        encoders: vec![EncoderCapability {
            codec: "h264".into(),
            max_resolution: "3840x2160".into(),
            max_framerate: 60,
            formats: vec!["NV12".into()],
            gates: EncoderGates {
                four_k_60: EncoderGateStatus::Untested,
                reason: Some("board drill todo 36 pending".into()),
            },
        }],
        sources: vec![VideoSourceCap {
            id: "hdmi".into(),
            supports_audio: true,
            supports_resolution_override: true,
            supports_framerate_override: true,
            default_resolution: "1080p".into(),
            default_framerate: 30,
        }],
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
        preview: Some(PreviewAvailability {
            enabled: true,
            port: Some(9997),
            bound: true,
            preview_hw_capability: Some(true),
        }),
        network_embedded_audio: None,
        features: Some(vec![
            "video-passthrough".into(),
            "composition".into(),
            cerastream_ipc::constants::CAPTURE_SELECTION_CLEAR_FEATURE.into(),
            cerastream_ipc::constants::ATTEMPT_SCOPED_START_FEATURE.into(),
            cerastream_ipc::constants::STATUS_SNAPSHOT_FEATURE.into(),
            cerastream_ipc::constants::PREPARE_START_FENCE_FEATURE.into(),
            cerastream_ipc::constants::PICTURE_SHAPE_FEATURE.into(),
            cerastream_ipc::constants::SOURCE_ORIENTATION_FEATURE.into(),
        ]),
        pixel_paths: Some(cerastream_ipc::messages::PixelPaths::SiliconOnly),
    };
    e.method_result("get-capabilities", &capabilities);
    capabilities.prepare_handle = Some(None);
    e.emit(
        "get-capabilities.result-prepare-unavailable",
        json!({"group":"method-result","method":"get-capabilities"}),
        &capabilities,
    );
    e.method_params("prepare-start", &PrepareStartParams { prepare_handle });
    let fence = FencePrepare {
        instance_id: hello.instance_id.unwrap(),
        prepare_handle,
    };
    e.method_params("fence-prepare", &fence);
    e.method_result("fence-prepare", &fence.fenced());

    emit_change_config(&mut e);

    emit_attempt_methods(&mut e);
    emit_audio_mix_method(&mut e);
    emit_events(&mut e);
    emit_capture_statuses(&mut e);
    emit_envelopes(&mut e);
    emit_idle_meters_and_source_follow(&mut e);
    emit_mic_routes(&mut e);

    assert_eq!(e.manifest.len(), 106, "fixture corpus count drifted");
    emit_picture_shape(&mut e);
    assert_eq!(e.manifest.len(), 111, "picture shape fixture count drifted");
    emit_orientation(&mut e);
    assert_eq!(e.finish(), 112, "orientation fixture count drifted");
}

fn emit_subscribe_events(e: &mut Emitter) {
    e.method_params(
        "subscribe-events",
        &SubscribeEventsParams {
            authority: None,
            topics: Some(vec![EventTopic::Status, EventTopic::Error]),
            snapshot: None,
        },
    );
    e.emit(
        "method.subscribe-events.params-snapshot",
        json!({ "group": "method-params", "method": "subscribe-events" }),
        &SubscribeEventsParams {
            authority: None,
            topics: Some(vec![EventTopic::Status]),
            snapshot: Some(true),
        },
    );
    e.emit(
        "event.status-snapshot",
        json!({ "group": "event", "topic": "status" }),
        &EventEnvelope::new(Event::status(StreamState::Idle, false, None).as_snapshot()),
    );
    e.method_result(
        "subscribe-events",
        &SubscribeEventsResult {
            subscribed: vec![EventTopic::Status, EventTopic::Error],
        },
    );
}

fn emit_mic_routes(e: &mut Emitter) {
    let proof = format!("mic-report-v1:{}", "ab".repeat(32));
    e.method_params(
        "check-mic-routes",
        &CheckMicRoutesParams {
            audio: AudioConfig {
                backend: Some(AudioBackendWire::Alsa),
                mode: Some(AudioMode::Device),
                device: Some("hw:CARD=USB,DEV=0".into()),
                ..AudioConfig::default()
            },
            network: false,
            operation: MicRouteOperation::Verify {
                expected: vec![proof.clone()],
            },
        },
    );
    e.method_result(
        "check-mic-routes",
        &CheckMicRoutesResult::Checked {
            proofs: vec![proof],
        },
    );
    e.emit(
        "check-mic-routes.unavailable-result",
        json!({ "group": "method-result", "method": "check-mic-routes" }),
        &CheckMicRoutesResult::Unavailable,
    );
}

fn emit_attempt_methods(e: &mut Emitter) {
    let id = "987fa037-ff9a-4dfa-b1e3-1c23ef05a6ca"
        .to_owned()
        .try_into()
        .unwrap();
    e.method_result(
        "prepare-start",
        &PrepareStartResult {
            attempt_id: id,
            expires_in_ms: 30_000,
        },
    );
    let id = "987fa037-ff9a-4dfa-b1e3-1c23ef05a6ca"
        .to_owned()
        .try_into()
        .unwrap();
    let cancel = CancelStart { attempt_id: id };
    e.method_params("cancel-start", &cancel);
    e.method_result("cancel-start", &cancel);
    // ---- lifecycle-authority ----
    e.emit(
        "stop.targeted-params",
        json!({"group": "method-params", "method": "stop"}),
        &StopParams {
            reason: None,
            attempt_id: Some(cancel.attempt_id.clone()),
            cause: Some(StopCause::Operator),
            discard_change: None,
        },
    );
    use TargetedStopOutcome::{NotStarted, NotTarget, Quarantined, Released, Retiring};
    for (name, outcome, state) in [
        ("released", Released, StreamState::Idle),
        ("retiring", Retiring, StreamState::Stopping),
        ("quarantined", Quarantined, StreamState::Stopping),
        ("not-started", NotStarted, StreamState::Idle),
        ("not-target", NotTarget, StreamState::Streaming),
    ] {
        e.emit(
            &format!("stop.targeted-{name}-result"),
            json!({"group": "method-result", "method": "stop"}),
            &StopResult {
                state,
                attempt_id: Some(cancel.attempt_id.clone()),
                outcome: Some(outcome),
            },
        );
    }
    e.emit(
        "method.subscribe-events.params-authority",
        json!({"group": "method-params", "method": "subscribe-events"}),
        &SubscribeEventsParams {
            topics: Some(vec![EventTopic::Status]),
            snapshot: Some(true),
            authority: Some(true),
        },
    );
    let live_only = ReloadConfigParams {
        live_only: Some(true),
        stream_id: Some(cancel.attempt_id.clone()),
        bitrate: Some(ReloadBitrate {
            min_bitrate: Some(500),
            max_bitrate: Some(4000),
            balancer: None,
        }),
        audio: Some(ReloadAudioConfig {
            backend: Some(AudioBackendWire::Alsa),
            delay_ms: None,
            delay_ms_signed: None,
            meter_device: None,
        }),
        ..ReloadConfigParams::default()
    };
    e.emit(
        "reload-config.live-only-params",
        json!({"group": "method-params", "method": "reload-config"}),
        &live_only,
    );
    let backend_only = ReloadConfigParams {
        audio: live_only.audio.clone(),
        ..ReloadConfigParams::default()
    };
    for (name, live, applied, control, applies) in [
        (
            "applied",
            ReloadLive::Applied,
            ReloadConfigParams {
                live_only: None,
                stream_id: None,
                ..live_only.clone()
            },
            Some(BitrateControl::Encoder),
            Some(ReloadApplies::NextSession),
        ),
        (
            "next-only",
            ReloadLive::NextOnly,
            backend_only,
            None,
            Some(ReloadApplies::NextSession),
        ),
        (
            "not-live",
            ReloadLive::NotLive,
            ReloadConfigParams::default(),
            None,
            None,
        ),
    ] {
        e.emit(
            &format!("reload-config.live-{name}-result"),
            json!({"group": "method-result", "method": "reload-config"}),
            &ReloadConfigResult {
                live: Some(live),
                applied,
                bitrate_control: control,
                reason: None,
                applies,
            },
        );
    }
    let live = AuthorityView {
        stream_id: Some(cancel.attempt_id.clone()),
        vacant: false,
        capture_transition_active: false,
        stop_cause: Some(StopCause::Operator),
        last_end: None,
    };
    let ended = AuthorityView {
        stream_id: None,
        vacant: true,
        capture_transition_active: false,
        stop_cause: None,
        last_end: Some(StreamEnd {
            stream_id: cancel.attempt_id.clone(),
            outcome: StopOutcome::Released,
            cause: StopCause::Operator,
            live_ms: 61_000,
        }),
    };
    let mut encode = ActiveEncode::new("h264".into(), "1920x1080".into(), 59.94);
    encode.pipeline_playing = Some(true);
    encode.frames_emitted = Some(17);
    let snapshot = Event::status(StreamState::Streaming, true, None)
        .with_authority(&AuthorityView {
            stop_cause: None,
            ..live.clone()
        })
        .as_snapshot()
        .with_active_encode(Some(encode));
    for (name, status) in [
        ("event.status-authority-encode-snapshot", snapshot),
        (
            "event.status-authority-recovery-snapshot",
            Event::status(StreamState::Streaming, true, None)
                .with_authority(&AuthorityView {
                    capture_transition_active: true,
                    stop_cause: None,
                    ..live.clone()
                })
                .as_snapshot(),
        ),
        (
            "event.status-authority-live",
            Event::status(StreamState::Stopping, false, None)
                .with_attempt(Some(cancel.attempt_id.clone()))
                .with_authority(&live),
        ),
        (
            "event.status-authority-ended",
            Event::status(StreamState::Idle, false, None).with_authority(&ended),
        ),
        (
            "event.status-authority-snapshot",
            Event::status(StreamState::Idle, false, None)
                .with_authority(&ended)
                .as_snapshot(),
        ),
    ] {
        e.emit(
            name,
            json!({"group": "event", "topic": "status"}),
            &EventEnvelope::new(status),
        );
    }
    e.emit(
        "start.scoped-params",
        json!({"group": "method-params", "method": "start"}),
        &StartRequest {
            config: sample_start_params(),
            attempt_id: Some(cancel.attempt_id.clone()),
        },
    );
    e.emit(
        "start.scoped-result",
        json!({"group": "method-result", "method": "start"}),
        &AttemptStartResult {
            started: StartResult {
                locked_size: None,
                session_id: "cs-1".into(),
                state: StreamState::Streaming,
                session_audio: SessionAudio::default(),
            },
            attempt_id: cancel.attempt_id.clone(),
        },
    );
    e.emit(
        "event.status-scoped",
        json!({"group": "event", "topic": "status"}),
        &EventEnvelope::new(
            Event::status(StreamState::Streaming, true, None)
                .with_attempt(Some(cancel.attempt_id.clone())),
        ),
    );
    let pending = EngineError::StopRetiring(cancel.attempt_id.clone());
    e.envelope(
        "envelope.error-stop-retiring",
        "error",
        &ErrorResponse::application(
            Some(RequestId::Number(5)),
            pending.rpc_code(),
            pending.to_string(),
            pending.rpc_data(),
        ),
    );
    for (name, outcome, status) in [
        (
            "event.status-stop-released",
            StopOutcome::Released,
            Event::status(StreamState::Idle, false, None),
        ),
        (
            "event.status-stop-quarantined-snapshot",
            StopOutcome::Quarantined,
            Event::status(StreamState::Stopping, false, None)
                .with_attempt(Some(cancel.attempt_id.clone()))
                .as_snapshot(),
        ),
    ] {
        e.emit(
            name,
            json!({"group": "event", "topic": "status"}),
            &EventEnvelope::new(status.with_stop_settlement(Some(StopSettlement {
                attempt_id: cancel.attempt_id.clone(),
                outcome,
            }))),
        );
    }
    e.envelope(
        "envelope.error-not-owner",
        "error",
        &ErrorResponse::application(
            Some(RequestId::Number(4)),
            RpcErrorCode::StateNotOwner,
            "no matching Start attempt",
            None,
        ),
    );
}

fn emit_orientation(e: &mut Emitter) {
    e.emit(
        "start.orientation-params",
        json!({"group":"method-params","method":"start"}),
        &StartParams {
            pipeline: "auto".into(),
            source_orientation: Some(cerastream_ipc::messages::SourceOrientation::Portrait),
            input_mode: Some(CaptureDeviceKind::Mjpeg),
            resolution: Some("1920x1080".into()),
            composition: None,
            ..sample_start_params()
        },
    );
}

fn emit_picture_shape(e: &mut Emitter) {
    use cerastream_ipc::messages::{ChangeReceipt, PictureShape};
    let locked_size = Some("1080x1920".to_owned());
    e.emit(
        "start.shape-params",
        json!({"group":"method-params","method":"start"}),
        &StartParams {
            picture_shape: Some(PictureShape::Vertical),
            locked_size: locked_size.clone(),
            resolution: Some("1920x1080".into()),
            composition: None,
            ..sample_start_params()
        },
    );
    e.emit(
        "start.shape-result",
        json!({"group":"method-result","method":"start"}),
        &StartResult {
            locked_size: locked_size.clone(),
            session_id: "cs-1".into(),
            state: StreamState::Streaming,
            session_audio: SessionAudio::default(),
        },
    );
    e.emit(
        "change-config.shape-params",
        json!({"group":"method-params","method":"change-config"}),
        &ChangeConfigParams {
            picture_shape: Some(PictureShape::Vertical),
            ..Default::default()
        },
    );
    e.emit(
        "change-config.shape-result",
        json!({"group":"method-result","method":"change-config"}),
        &ChangeConfigResult {
            locked_size: locked_size.clone(),
            attempt_id: "apply-1".into(),
            phase: ConfigChangePhase::Applied,
            state: StreamState::Streaming,
            reason: None,
        },
    );
    e.emit(
        "get-change-receipt.shape-result",
        json!({"group":"method-result","method":"get-change-receipt"}),
        &ChangeReceipt::Settled {
            locked_size,
            phase: ConfigChangePhase::Applied,
            reason: None,
        },
    );
}

fn emit_change_config(e: &mut Emitter) {
    use cerastream_ipc::config_change::{AckChangeReceiptResult, ChangeReceipt, ChangeReceiptKey};

    e.method_params(
        "change-config",
        &ChangeConfigParams {
            resolution: Some("1280x720".into()),
            framerate: Some(30.0),
            input_id: Some(None),
            input_mode: Some(None),
            composition: Some(None),
            failover_rate_policy: Some(FailoverRatePolicy::Adapt),
            ..Default::default()
        },
    );
    e.method_result(
        "change-config",
        &ChangeConfigResult {
            locked_size: None,
            attempt_id: "cc-1".into(),
            phase: ConfigChangePhase::Applied,
            state: StreamState::Streaming,
            reason: None,
        },
    );

    let stream: cerastream_ipc::start_attempt::StartAttemptId =
        "6a1b2c3d-4e5f-4a7b-8c9d-0e1f2a3b4c5d"
            .to_string()
            .try_into()
            .unwrap();
    let key = ChangeReceiptKey {
        instance_id: uuid::Uuid::parse_str("3f2a6c1e-8d4b-4e9a-9c1f-0b7d5e6a2c48").unwrap(),
        stream_id: stream.clone(),
        attempt_id: "apply-1".to_string().try_into().unwrap(),
    };
    e.emit(
        "change-config.receipt-params",
        json!({"group": "method-params", "method": "change-config"}),
        &ChangeConfigParams {
            stream_id: Some(stream),
            attempt_id: Some(key.attempt_id.clone()),
            receipt: true,
            resolution: Some("1280x720".into()),
            ..Default::default()
        },
    );
    e.method_params("get-change-receipt", &key);
    e.method_result(
        "get-change-receipt",
        &ChangeReceipt::Settled {
            locked_size: None,
            phase: ConfigChangePhase::Applied,
            reason: None,
        },
    );
    for (name, receipt) in [
        (
            "stopped",
            ChangeReceipt::Settled {
                locked_size: None,
                phase: ConfigChangePhase::RollbackFailed,
                reason: Some("stopped".into()),
            },
        ),
        ("pending", ChangeReceipt::Pending),
        ("not-found", ChangeReceipt::NotFound),
        ("instance-mismatch", ChangeReceipt::InstanceMismatch),
    ] {
        e.emit(
            &format!("get-change-receipt.{name}-result"),
            json!({"group": "method-result", "method": "get-change-receipt"}),
            &receipt,
        );
    }
    e.method_params("ack-change-receipt", &key);
    e.method_result(
        "ack-change-receipt",
        &AckChangeReceiptResult { retired: true },
    );
    let full = EngineError::ChangeReceiptCapacity;
    e.envelope(
        "envelope.error-change-receipt-capacity",
        "error",
        &ErrorResponse::application(
            Some(RequestId::Number(6)),
            full.rpc_code(),
            full.to_string(),
            full.rpc_data(),
        ),
    );
}

fn emit_envelopes(e: &mut Emitter) {
    // ---- raw envelopes ----
    e.envelope(
        "envelope.request",
        "request",
        &Request {
            jsonrpc: JsonRpcV2,
            id: RequestId::Number(7),
            method: "set-bitrate".into(),
            params: Some(json!({ "max_bitrate": 6000 })),
        },
    );
    e.envelope(
        "envelope.response",
        "response",
        &Response::new(
            RequestId::Number(7),
            json!({ "applied": { "max_bitrate": 6000 } }),
        ),
    );
    e.envelope(
        "envelope.error",
        "error",
        &ErrorResponse::application(
            Some(RequestId::Number(7)),
            RpcErrorCode::ParamsInvalid,
            "invalid params: capture-source-unavailable",
            Some(json!({
                "capture_causes": [{
                    "device": "/dev/video0",
                    "cause": "negotiation_failed"
                }]
            })),
        ),
    );
}

fn emit_audio_mix_method(e: &mut Emitter) {
    e.method_params(
        "set-audio-mix",
        &SetAudioMixParams {
            inputs: vec![AudioMixUpdate {
                input_id: "embedded".into(),
                gain_db: Some(-12.5),
                mute: Some(false),
                delay_ms: Some(250),
            }],
        },
    );
    e.method_result(
        "set-audio-mix",
        &SetAudioMixResult {
            inputs: vec![AudioMixState {
                input_id: "embedded".into(),
                gain_db: -12.5,
                mute: false,
                delay_ms: 250,
                bound_device: None,
                tracks: None,
            }],
        },
    );
}

fn mix_input(input_id: &str, tracks: Vec<u8>) -> AudioInputConfig {
    AudioInputConfig {
        input_id: input_id.into(),
        tracks,
        gain_db: None,
        mute: None,
        delay_ms: None,
        silent: None,
        device: None,
    }
}

fn mix_start(inputs: Vec<AudioInputConfig>) -> StartParams {
    StartParams {
        audio: Some(AudioConfig {
            inputs: Some(inputs),
            ..AudioConfig::default()
        }),
        ..sample_start_params()
    }
}

fn emit_idle_meters_and_source_follow(e: &mut Emitter) {
    let targets = vec![
        MeterTarget {
            input_id: AUDIO_SOURCE_INPUT_ID.into(),
            device: "hw:CARD=HDMI".into(),
            backend: Some(AudioBackendWire::Alsa),
        },
        MeterTarget {
            input_id: "hw:CARD=USB".into(),
            device: "hw:CARD=USB".into(),
            backend: None,
        },
    ];
    e.method_params(
        "set-meter-targets",
        &SetMeterTargetsParams {
            targets: targets.clone(),
        },
    );
    e.method_result("set-meter-targets", &SetMeterTargetsResult { targets });
    e.emit(
        "event.audio-level-input-states",
        json!({ "group": "event", "topic": "audio-level" }),
        &EventEnvelope::new(Event::AudioLevel {
            seq: 11,
            inputs: vec![AudioInputLevel {
                input_id: AUDIO_SOURCE_INPUT_ID.into(),
                channels: 2,
                rms_db: vec![-20.0, -21.0],
                peak_db: vec![-6.0, -7.0],
            }],
            source: None,
            channels: None,
            rms_db: None,
            peak_db: None,
            floor_db: None,
            unavailable: None,
            reason: None,
            input_states: vec![
                AudioInputMeterState {
                    input_id: AUDIO_SOURCE_INPUT_ID.into(),
                    state: MeterInputState::Level,
                },
                AudioInputMeterState {
                    input_id: "hw:CARD=USB".into(),
                    state: MeterInputState::NoSignal,
                },
            ],
        }),
    );

    for (stem, device) in [
        ("rebind-silence", AUDIO_SILENCE_INPUT_ID),
        ("rebind-device", "hw:CARD=USB"),
    ] {
        e.emit(
            &format!("switch-audio.{stem}-params"),
            json!({ "group": "method-params", "method": "switch-audio" }),
            &SwitchAudioParams {
                audio_input_id: device.into(),
                mode: None,
                input_id: Some(AUDIO_SOURCE_INPUT_ID.into()),
            },
        );
        e.emit(
            &format!("switch-audio.{stem}-result"),
            json!({ "group": "method-result", "method": "switch-audio" }),
            &SwitchAudioResult {
                active_audio_input: AUDIO_SOURCE_INPUT_ID.into(),
                mode: InputMode::Manual,
                bound_device: Some(device.into()),
            },
        );
    }

    e.method_params("get-audio-mix", &json!({}));
    e.method_result(
        "get-audio-mix",
        &GetAudioMixResult {
            session_seq: 7,
            inputs: vec![
                AudioMixState {
                    input_id: AUDIO_SOURCE_INPUT_ID.into(),
                    gain_db: -3.0,
                    mute: false,
                    delay_ms: 120,
                    bound_device: Some("hw:CARD=HDMI".into()),
                    tracks: Some(vec![1]),
                },
                AudioMixState {
                    input_id: "hw:CARD=USB".into(),
                    gain_db: 0.0,
                    mute: true,
                    delay_ms: 0,
                    bound_device: Some("hw:CARD=USB".into()),
                    tracks: Some(vec![1, 2]),
                },
            ],
        },
    );

    let source = AudioInputConfig {
        device: Some("hw:CARD=USB".into()),
        ..mix_input(AUDIO_SOURCE_INPUT_ID, vec![1])
    };
    let silent = AudioInputConfig {
        silent: Some(true),
        ..mix_input(AUDIO_SILENT_SOURCE_INPUT_ID, vec![1])
    };
    let mic = mix_input("hw:CARD=Device", vec![2]);
    e.emit(
        "start.source-leg-params",
        json!({ "group": "method-params", "method": "start" }),
        &mix_start(vec![source, mic.clone()]),
    );
    e.emit(
        "start.silent-source-params",
        json!({ "group": "method-params", "method": "start" }),
        &mix_start(vec![silent, mic]),
    );
    e.emit(
        "start.session-audio-result",
        json!({ "group": "method-result", "method": "start" }),
        &StartResult {
            locked_size: None,
            session_id: "cs-2".into(),
            state: StreamState::Streaming,
            session_audio: SessionAudio {
                session_seq: Some(4),
                audio_launch: Some(AudioLaunch::Single),
                audio_device: Some("hw:CARD=USB".into()),
                audio_silenced: Some(false),
            },
        },
    );
    let mut status = Event::status(StreamState::Streaming, true, Some("video0".into()));
    if let Event::Status { session_audio, .. } = &mut status {
        *session_audio = SessionAudio {
            session_seq: Some(4),
            audio_launch: Some(AudioLaunch::Single),
            audio_device: Some("hw:CARD=USB".into()),
            audio_silenced: Some(true),
        };
    }
    e.emit(
        "event.status-session-audio",
        json!({ "group": "event", "topic": "status" }),
        &EventEnvelope::new(status),
    );
}

#[test]
fn capture_cap_media_type_is_additive() {
    let cap = CaptureCap {
        width: Some(1920),
        height: Some(1080),
        framerate: Some("30/1".into()),
        media_type: Some("video/x-h265".into()),
    };
    let wire = serde_json::to_string(&cap).unwrap();
    let back: CaptureCap = serde_json::from_str(&wire).unwrap();
    assert_eq!(cap, back, "media_type cap round-trip");

    // Legacy producers omit media_type entirely; it must still deserialize.
    let legacy = r#"{"width":1920,"height":1080,"framerate":"30/1"}"#;
    let decoded: CaptureCap = serde_json::from_str(legacy).unwrap();
    assert_eq!(decoded.media_type, None, "legacy cap has no media_type");

    // None must not emit the key (skip_serializing_if), preserving legacy bytes.
    let reencoded = serde_json::to_string(&decoded).unwrap();
    assert!(
        !reencoded.contains("media_type"),
        "absent media_type must not serialize"
    );
}

#[test]
fn capture_device_alsa_card_id_is_additive() {
    let audio = sample_audio_device();
    let wire = serde_json::to_string(&audio).unwrap();
    let back: CaptureDevice = serde_json::from_str(&wire).unwrap();
    assert_eq!(audio, back, "alsa_card_id device round-trip");

    // Legacy producers omit alsa_card_id entirely; it must still deserialize.
    let legacy = r#"{"input_id":"video0","device_path":"/dev/video0","display_name":"Cam","media_class":"video"}"#;
    let decoded: CaptureDevice = serde_json::from_str(legacy).unwrap();
    assert_eq!(
        decoded.alsa_card_id, None,
        "legacy device has no alsa_card_id"
    );

    // None must not emit the key (skip_serializing_if), so a video device stays
    // byte-identical to a legacy producer's payload.
    let reencoded = serde_json::to_string(&sample_device()).unwrap();
    assert!(
        !reencoded.contains("alsa_card_id"),
        "absent alsa_card_id must not serialize on video devices"
    );
}
