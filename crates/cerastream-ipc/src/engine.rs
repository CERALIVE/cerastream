//! The engine-facing control seam (ADR-0002).
//!
//! [`EngineControl`] is the trait the IPC server dispatches commands into. It is
//! defined **here**, in the public-contract crate, and implemented by the engine
//! (`cerastream-core`, Task 29) or a bin-side adapter — so `cerastream-ipc` never
//! depends on `cerastream-core`. That keeps the dependency edge pointing
//! core → ipc and lets the IPC layer be unit-tested against a mock with no engine.
//!
//! Each method maps 1:1 onto a v1 request. Subscriptions and the binary preview
//! stream are owned by the server/event bus, not the engine — the engine only
//! *produces* events (published through [`crate::EventBus`]).

use async_trait::async_trait;

use crate::error::EngineError;
use crate::messages::{
    GetCapabilitiesResult, ListDevicesParams, ListDevicesResult, PreviewSessionParams,
    PreviewSessionResult, ReloadConfigParams, ReloadConfigResult, SetBitrateParams,
    SetBitrateResult, StartParams, StartResult, StopParams, StopResult, SwitchAudioParams,
    SwitchAudioResult, SwitchInputParams, SwitchInputResult,
};

/// The control surface the IPC server drives. Implementations carry the real
/// engine behaviour; the IPC crate stays dispatch-only (no business logic).
///
/// `EngineError` returned by any method is mapped by the server onto the
/// corresponding Tier-1 RPC error (`error.rpc_code`).
#[async_trait]
pub trait EngineControl: Send + Sync + 'static {
    /// Start the streaming pipeline (encode → bond → SRT).
    async fn start(&self, params: StartParams) -> Result<StartResult, EngineError>;

    /// Stop the streaming pipeline. Idempotent (stopping while idle succeeds).
    async fn stop(&self, params: Option<StopParams>) -> Result<StopResult, EngineError>;

    /// Hot-reload engine config (replaces `SIGHUP`); returns the applied values.
    async fn reload_config(
        &self,
        params: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError>;

    /// Hot-adjust max bitrate while streaming; returns the post-clamp applied value.
    async fn set_bitrate(&self, params: SetBitrateParams) -> Result<SetBitrateResult, EngineError>;

    /// Switch the active capture source (manual) or hand selection to failover (auto).
    async fn switch_input(
        &self,
        params: SwitchInputParams,
    ) -> Result<SwitchInputResult, EngineError>;

    /// Switch the active audio source by driving the live audio `fallbackswitch`
    /// `active-pad` (the Task-17 `AudioSwitchGraph`). An unknown audio id returns
    /// [`EngineError::AudioDeviceNotFound`], never the video `DeviceNotFound`.
    async fn switch_audio(
        &self,
        params: SwitchAudioParams,
    ) -> Result<SwitchAudioResult, EngineError>;

    /// Enumerate capture devices (`GstDeviceMonitor`, de-duped by device path).
    async fn list_devices(
        &self,
        params: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError>;

    /// Control a local preview session (WebCodecs binary tier / WebRTC signaling).
    async fn preview_session(
        &self,
        params: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError>;

    /// Report the static capability contract (Tier-1 platform, Tier-3 encoder, supported sources).
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError>;

    /// The current always-on audio-meter snapshot (ADR-0007 §8), for hydrating a
    /// late `audio-level` subscriber: the last known level, or an `unavailable`
    /// event when no owner is live. Additive (Todo 21) with a `None` default so a
    /// legacy/mock engine that never produces meter events opts out — the server
    /// then simply sends no hydration frame.
    async fn audio_meter_snapshot(&self) -> Option<crate::events::Event> {
        None
    }
}
