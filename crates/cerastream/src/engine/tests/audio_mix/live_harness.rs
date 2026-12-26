use std::sync::mpsc;
use std::time::{Duration, Instant};

use cerastream_core::preview::AudioLevel;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    BalancerAlgorithm, GetAudioMixResult, MeterTarget, SetAudioMixParams, SetAudioMixResult,
    StreamState, SwitchAudioResult,
};
use gst::prelude::*;
use gstreamer as gst;
use serde_json::{json, Value};

use super::super::super::audio_meter::mode::MeterMode;
use super::super::{harness::*, params};

pub struct Live {
    pub h: Harness,
    levels: mpsc::Receiver<(String, AudioLevel)>,
    events: tokio::sync::broadcast::Receiver<std::sync::Arc<cerastream_ipc::events::EventEnvelope>>,
}

impl Live {
    pub fn new(audio: Value) -> Self {
        Self::on(Harness::new(audio.clone()), audio)
    }

    /// A mix whose program comes from a network source.
    pub fn network(audio: Value) -> Self {
        Self::on(Harness::network(audio.clone()), audio)
    }

    pub(super) fn on(h: Harness, audio: Value) -> Self {
        let bus = cerastream_ipc::EventBus::new();
        let events = bus.subscribe();
        h.engine.set_bus(bus);
        // The cards are invented. Without this the idle meter would ask the host's PipeWire for
        // them, and a refusal there can hold up the levels a test reads for over a second.
        h.engine.audio_meter.lock().set_targets(&[MeterTarget {
            input_id: "idle".into(),
            device: "embedded".into(),
            backend: None,
        }]);
        let backend = if on_pipewire() {
            cerastream_core::config::AudioBackend::Pipewire
        } else {
            cerastream_core::config::AudioBackend::Alsa
        };
        h.engine
            .audio_meter_begin_stream(&MeterMode::ProgramAudio, backend)
            .unwrap();
        h.engine.audio_meter_confirm_stream(true);
        let (tx, levels) = mpsc::channel();
        h.pipeline
            .bus()
            .unwrap()
            .set_sync_handler(move |_, message| {
                if let (Some(source), Some(level)) = (
                    message.src(),
                    message.structure().and_then(AudioLevel::from_structure),
                ) {
                    let _ = tx.send((source.name().to_string(), level));
                }
                gst::BusSyncReply::Pass
            });
        let mut session = h.session();
        h.engine
            .spawn_threads(&mut session, BalancerAlgorithm::Fixed);
        {
            let mut inner = h.engine.inner.lock();
            let start = params(audio);
            inner.current_params = Some(start.clone());
            inner.intent.on_operator_start(start);
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }
        h.play();
        Self { h, levels, events }
    }

    pub async fn update(&self, inputs: Value) -> SetAudioMixResult {
        use cerastream_ipc::engine::EngineControl;
        self.h
            .engine
            .set_audio_mix(
                serde_json::from_value::<SetAudioMixParams>(json!({"inputs": inputs})).unwrap(),
            )
            .await
            .unwrap()
    }

    /// `switch-audio { audio_input_id: device, input_id: leg }` on the running mix.
    pub async fn rebind(&self, leg: &str, device: &str) -> Result<SwitchAudioResult, EngineError> {
        use cerastream_ipc::engine::EngineControl;
        self.h
            .engine
            .switch_audio(
                serde_json::from_value(json!({"audio_input_id": device, "input_id": leg})).unwrap(),
            )
            .await
    }

    pub async fn mix_state(&self) -> GetAudioMixResult {
        use cerastream_ipc::engine::EngineControl;
        self.h.engine.get_audio_mix().await.unwrap()
    }

    /// The `bound_device` `get-audio-mix` reports for `leg`.
    pub async fn bound(&self, leg: &str) -> String {
        let state = self.mix_state().await;
        let input = state.inputs.iter().find(|input| input.input_id == leg);
        input.and_then(|input| input.bound_device.clone()).unwrap()
    }

    pub fn level(&self, name: &str, accepts: impl Fn(&AudioLevel) -> bool) -> AudioLevel {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (source, level) = self
                .levels
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("requested live level within two seconds");
            if source == name && accepts(&level) {
                return level;
            }
        }
    }

    pub fn event(&mut self, accepts: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            self.levels
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("audio-level event within two seconds of live level signals");
            self.h.engine.audio_meter_tick();
            while let Ok(envelope) = self.events.try_recv() {
                let event = &envelope.params;
                if accepts(event) {
                    return event.clone();
                }
            }
        }
    }

    pub fn same_pipeline(&self) {
        assert_eq!(
            self.h
                .engine
                .inner
                .lock()
                .session
                .as_ref()
                .unwrap()
                .pipeline,
            self.h.pipeline,
            "a live audio control must keep the pipeline instance"
        );
        self.h.assert_no_error();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let session = self.h.engine.inner.lock().session.take();
        if let Some(mut session) = session {
            session.teardown();
        }
        self.h.pipeline.bus().unwrap().unset_sync_handler();
    }
}
