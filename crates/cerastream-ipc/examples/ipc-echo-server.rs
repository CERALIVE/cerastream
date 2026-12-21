//! A runnable cerastream control server for live QA (ADR-0002).
//!
//! Binds the control socket (honoring `CERASTREAM_IPC_DIR`), serves the JSON-RPC
//! control plane against a demo engine, and publishes a `status` heartbeat event
//! every 500 ms so subscribers have a continuous stream to observe. Disconnects are
//! logged via `tracing`, so the client-crash QA can show the survivor keeps serving.
//!
//! ```text
//! CERASTREAM_IPC_DIR=/tmp/cerastream-qa cargo run --example ipc-echo-server
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cerastream_ipc::constants::PREVIEW_SOCKET_PATH;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    AppliedBitrate, BitrateRangeCaps, CaptureCap, CaptureDevice, ChangeConfigParams,
    ChangeConfigResult, ConfigChangePhase, EncoderCaps, GetCapabilitiesResult, ListDevicesParams,
    ListDevicesResult, MediaClass, PlatformCaps, PreviewSessionParams, PreviewSessionResult,
    PreviewTier, PreviewTransport, ReloadConfigParams, ReloadConfigResult, SetBitrateParams,
    SetBitrateResult, StartParams, StartResult, StopParams, StopResult, StreamState,
    SwitchAudioParams, SwitchAudioResult, SwitchInputParams, SwitchInputResult, VideoSourceCap,
};
use cerastream_ipc::server::{bind_at, control_socket_path, IpcServer};
use cerastream_ipc::session_switch::ListSwitchTargetsResult;

/// Demo engine: tracks a streaming flag and echoes setters. No real pipeline.
#[derive(Default)]
struct DemoEngine {
    streaming: AtomicBool,
}

#[async_trait]
impl EngineControl for DemoEngine {
    async fn list_switch_targets(&self) -> Result<ListSwitchTargetsResult, EngineError> {
        Ok(ListSwitchTargetsResult::default())
    }

    async fn start(&self, p: StartParams) -> Result<StartResult, EngineError> {
        if p.pipeline == "capture-probe-error" {
            return Err(EngineError::CaptureUnavailable {
                message: "capture-source-unavailable: no capture input reached PLAYING".to_string(),
                capture_causes: vec![CaptureCauseEntry {
                    device: p.input_id.unwrap_or_else(|| "/dev/video0".to_string()),
                    cause: CaptureCause::NegotiationFailed,
                }],
            });
        }
        self.streaming.store(true, Ordering::SeqCst);
        Ok(StartResult {
            locked_size: None,
            session_id: "demo-session".into(),
            state: StreamState::Streaming,
            session_audio: Default::default(),
        })
    }

    async fn stop(&self, _p: Option<StopParams>) -> Result<StopResult, EngineError> {
        self.streaming.store(false, Ordering::SeqCst);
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
        Ok(SetBitrateResult {
            applied: AppliedBitrate {
                max_bitrate: p.max_bitrate,
            },
            bitrate_control: None,
            reason: None,
        })
    }

    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        Ok(SwitchInputResult {
            active_input: p.input_id,
            mode: p.mode,
        })
    }

    // Reports the happy path only: the demo engine has no pipeline to fail, so it
    // cannot exercise reverted/rollback_failed. The FSM behind those lives in the
    // real engine's `config_change` tests.
    async fn change_config(
        &self,
        _p: ChangeConfigParams,
    ) -> Result<ChangeConfigResult, EngineError> {
        Ok(ChangeConfigResult {
            locked_size: None,
            attempt_id: "demo-change-1".into(),
            phase: ConfigChangePhase::Applied,
            state: StreamState::Streaming,
            reason: None,
        })
    }

    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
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
        Ok(ListDevicesResult {
            devices: vec![CaptureDevice {
                input_id: "video0".into(),
                device_path: "/dev/video0".into(),
                display_name: "Demo Cam Link".into(),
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
            }],
        })
    }

    async fn preview_session(
        &self,
        _p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        Ok(PreviewSessionResult {
            session_id: "demo-preview".into(),
            tier: PreviewTier::Webcodecs,
            transport: PreviewTransport::UdsBinary {
                socket: PREVIEW_SOCKET_PATH.into(),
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

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cerastream_ipc=debug,info".into()),
        )
        .init();

    let engine = Arc::new(DemoEngine::default());
    let server = IpcServer::with_default_handshake(engine.clone());
    let bus = server.event_bus();

    let path = control_socket_path();
    let listener = bind_at(&path)?;
    tracing::info!(socket = %path.display(), "ipc-echo-server listening");
    println!("listening on {}", path.display());

    // Heartbeat: a continuous status stream so subscribers always have something to
    // receive (drives the multi-client + client-crash QA).
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        loop {
            ticker.tick().await;
            let streaming = engine.streaming.load(Ordering::SeqCst);
            let state = if streaming {
                StreamState::Streaming
            } else {
                StreamState::Idle
            };
            bus.publish(Event::status(state, streaming, Some("video0".into())));
        }
    });

    server.serve(listener).await
}
