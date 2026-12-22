//! Transfer idle inputs to the program before the graph's build budget starts.
use super::{
    preview_lease_error, record_operator_start, BoundAudio, Engine, EngineError, Launch,
    StartParams,
};
use crate::engine::{
    audio_meter::mode::{meter_mode_for, MeterMode},
    output_size::{measure::StartCamera, needs_picture},
};
use cerastream_core::config::AudioBackend;
use std::time::Instant;

pub(super) struct Inputs {
    // The short libuvc open can hide the camera from discovery for the
    // remainder of Start. Retain its row until launch finishes or unwinds.
    _camera: Option<StartCamera>,
    pub audio_backend: AudioBackend,
    pub meter_mode: MeterMode,
}

impl Engine {
    pub(super) async fn handoff_inputs(
        &self,
        params: &mut StartParams,
        launch: Launch,
        scoped: bool,
        binding: Option<&BoundAudio>,
        requested: Instant,
        cancelled: impl Fn() -> bool,
    ) -> Result<Inputs, EngineError> {
        let check = || {
            if cancelled() {
                Err(self.fail_launch(EngineError::StartCancelled, None, launch))
            } else {
                Ok(())
            }
        };
        check()?;
        let measure = launch.owns_identity() && needs_picture(params);
        let camera = if measure || (launch.owns_identity() && params.orientation_owner.is_some()) {
            self.keep_start_camera(params)
        } else {
            None
        };
        // Remember the preview's row first, but never open its camera until
        // the preview has acknowledged NULL.
        self.preview_leg
            .enter_session()
            .map_err(|error| self.fail_launch(preview_lease_error(error), None, launch))?;
        check()?;
        if measure {
            if let Err(error) = self.measure_released(params, launch, requested).await {
                if self.inner.lock().retiring.is_some() {
                    return Err(error);
                }
                return Err(self.fail_launch(error, None, launch));
            }
            if !scoped {
                record_operator_start(&mut self.inner.lock(), params);
            }
        }
        let audio_backend = self
            .prepare_audio_backend(params.audio.as_ref(), binding.and_then(BoundAudio::backend))
            .await
            .map_err(|error| self.fail_launch(error, None, launch))?;
        check()?;
        #[cfg(test)]
        {
            let barrier = self.start_meter_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("meter handoff observer");
                resume.await.expect("resume meter handoff");
            }
        }
        check()?;
        // Release exclusive meter captures before opening the program's cards.
        // Use the program's backend even if a live reload moved the meter.
        let meter_mode = meter_mode_for(params);
        self.audio_meter_begin_stream(&meter_mode, audio_backend)
            .map_err(|code| {
                self.fail_launch(EngineError::Internal(code.to_string()), None, launch)
            })?;
        check()?;
        Ok(Inputs {
            _camera: camera,
            audio_backend,
            meter_mode,
        })
    }
}
