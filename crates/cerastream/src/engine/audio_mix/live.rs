//! Live writes use the admitted input membership and retain values for rebuilds.
use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    AudioMixState, GetAudioMixResult, SetAudioMixParams, SetAudioMixResult,
};
use gst::prelude::*;
use gstreamer as gst;

use super::super::encode::property_error;
use super::super::Engine;
use super::{element, invalid, source_pad, validate};

impl Engine {
    pub(crate) fn get_audio_mix_impl(&self) -> Result<GetAudioMixResult, EngineError> {
        // Without mixing the token is withheld, so the read stays unsupported, never inactive.
        if !super::available() {
            return Err(EngineError::Internal(
                "get-audio-mix is not supported by this engine".to_string(),
            ));
        }
        let inner = self.inner.lock();
        let (session, mix) = inner
            .running_mix()
            .ok_or_else(|| invalid("audio-mix-inactive"))?;
        let inputs = inner
            .current_params
            .as_ref()
            .and_then(|saved| saved.audio.as_ref()?.inputs.as_ref())
            .ok_or_else(|| EngineError::Internal("active mix has no input params".into()))?;
        let inputs = inputs
            .iter()
            .zip(&mix.graph.lock().legs)
            .map(|(input, leg)| AudioMixState {
                input_id: input.input_id.clone(),
                gain_db: input.gain_db.unwrap_or(0.0),
                mute: input.mute.unwrap_or(false),
                delay_ms: input.delay_ms.unwrap_or(0),
                bound_device: Some(leg.bound.clone()),
                tracks: Some(leg.tracks.clone()),
            })
            .collect();
        Ok(GetAudioMixResult {
            session_seq: session.launch.seq,
            inputs,
        })
    }

    pub(crate) fn set_audio_mix_impl(
        &self,
        params: SetAudioMixParams,
    ) -> Result<SetAudioMixResult, EngineError> {
        let mut inner = self.inner.lock();
        let (session, mix) = inner
            .running_mix()
            .ok_or_else(|| invalid("audio-mix-inactive"))?;
        let mut audio = inner
            .current_params
            .as_ref()
            .and_then(|saved| saved.audio.clone())
            .ok_or_else(|| EngineError::Internal("active mix has no audio params".into()))?;
        let mut writes = Vec::with_capacity(params.inputs.len());
        // Admit the whole batch before touching the live graph or stored params.
        for update in &params.inputs {
            let inputs = audio
                .inputs
                .as_mut()
                .ok_or_else(|| EngineError::Internal("active mix has no input params".into()))?;
            let index = inputs
                .iter()
                .position(|input| input.input_id == update.input_id)
                .ok_or_else(|| EngineError::AudioDeviceNotFound(update.input_id.clone()))?;
            let input = &mut inputs[index];
            let previous_delay_ms = input.delay_ms.unwrap_or(0);
            if let Some(gain) = update.gain_db {
                input.gain_db = Some(gain);
            }
            if let Some(mute) = update.mute {
                input.mute = Some(mute);
            }
            if let Some(delay) = update.delay_ms {
                input.delay_ms = Some(delay);
            }
            let volume = element(&session.pipeline, &format!("a_in_vol_{index}"))?;
            let delay = element(&session.pipeline, &format!("a_in_delay_{index}"))?;
            writes.push((
                index,
                volume,
                source_pad(&delay)?,
                i64::from(input.delay_ms.unwrap_or(0)) - i64::from(previous_delay_ms),
                AudioMixState {
                    input_id: input.input_id.clone(),
                    gain_db: input.gain_db.unwrap_or(0.0),
                    mute: input.mute.unwrap_or(false),
                    delay_ms: input.delay_ms.unwrap_or(0),
                    bound_device: None,
                    tracks: None,
                },
            ));
            // Check each update, so a later duplicate cannot hide an invalid value.
            validate(Some(&audio), true)?;
        }
        let mut applied = Vec::with_capacity(writes.len());
        // Held from the first write, so no level is named between a leg's change and the
        // time that change is heard from.
        let mut graph = mix.graph.lock();
        for (index, volume, delay, delay_change_ms, state) in writes {
            volume
                .set_property_checked("volume", 10.0f64.powf(state.gain_db / 20.0))
                .map_err(property_error)?;
            volume
                .set_property_checked("mute", state.mute)
                .map_err(property_error)?;
            delay.set_offset(delay.offset() + delay_change_ms * 1_000_000);
            if let Some(leg) = graph.legs.get_mut(index) {
                leg.since = leg.since.max(leg.settled());
            }
            applied.push(state);
        }
        drop(graph);
        let super::super::Inner {
            current_params,
            intent,
            ..
        } = &mut *inner;
        for saved in [current_params.as_mut(), intent.intended.as_mut()]
            .into_iter()
            .flatten()
        {
            saved.audio = Some(audio.clone());
        }
        Ok(SetAudioMixResult { inputs: applied })
    }
}
