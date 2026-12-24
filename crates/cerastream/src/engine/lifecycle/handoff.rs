//! Transfer idle inputs to the program before the graph's build budget starts.
use super::{
    preview_lease_error, record_operator_start, BoundAudio, Engine, EngineError, Launch,
    StartAttemptId, StartConnection, StartParams,
};
use crate::engine::{
    audio_meter::mode::{meter_mode_for, MeterMode},
    capture::{self, CaptureIntent},
    held_devices::camera_unavailable,
    output_size::{measure::StartCamera, needs_picture},
};
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{usb_attachment::UsbAttachment, DiscoveredDevice};
use std::time::{Duration, Instant};

const LISTING_WAIT: Duration = Duration::from_secs(2);

pub(super) struct Inputs {
    // A preview or short libuvc open can hide the camera from discovery for the
    // remainder of Start. Retain its row until launch finishes or unwinds.
    _camera: Option<StartCamera>,
    pub audio_backend: AudioBackend,
    pub meter_mode: MeterMode,
}

impl Engine {
    /// The kernel can expose a pick before udev, caps probing and debounce
    /// finish. Wait before orientation reads the list, never during a rebuild.
    pub(super) async fn wait_for_pick(
        &self,
        params: &StartParams,
        requested: Instant,
        attempt: Option<(&StartAttemptId, StartConnection)>,
    ) -> Result<(), EngineError> {
        use crate::engine::output_size::measure::SLICE;

        let Some(id) = params.input_id.as_deref() else {
            return Ok(());
        };
        let Some(index) = id.strip_prefix("/dev/video") else {
            return Ok(());
        };
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(());
        }
        let stop = self.stop_listing_wait.notified();
        let end = requested + LISTING_WAIT;
        if self.device_registry_guard().contains(id)
            || self.inner.lock().start_fenced()
            || self
                .preview_leg
                .present_device()
                .is_some_and(|d| d.id == id)
            || Instant::now() >= end
        {
            return Ok(());
        }
        let Ok(intent) = capture::capture_intent_from_pipeline(&params.pipeline) else {
            return Ok(());
        };
        if intent == CaptureIntent::TestPattern || capture::network_leg(intent).is_some() {
            return Ok(());
        }
        let root = capture::resolve::sysfs_root();
        let node = root.join(format!("sys/class/video4linux/video{index}"));
        if !node.is_dir() {
            return Ok(());
        }
        // A newly listed row with the same number can belong to a different unit.
        let picked = UsbAttachment::for_node(&root, &DiscoveredDevice::video(id, id));
        let began = Instant::now();
        #[cfg(test)]
        {
            let observer = self.listing_wait.lock().take();
            if let Some(send) = observer {
                send.send(attempt.map(|(id, _)| id.clone())).unwrap();
            }
        }
        tokio::pin!(stop);
        let result = loop {
            tokio::select! {
                biased;
                () = &mut stop => break Err(EngineError::StartCancelled),
                () = tokio::time::sleep_until((Instant::now() + SLICE).min(end).into()) => {}
            }
            self.lifecycle_jobs.check_open()?;
            if let Some((id, connection)) = attempt {
                self.inner.lock().reservations.check(id, connection)?;
            }
            if let Some(row) = self.device_registry_guard().get(id) {
                if row.usb_attachment != picked {
                    break Err(camera_unavailable(
                        id,
                        super::CaptureCause::SourceChanged,
                        "changed during discovery",
                    ));
                }
                break Ok(());
            }
            if Instant::now() >= end || !node.is_dir() {
                // Keep the existing diagnoses for missing picks and empty rosters.
                break Ok(());
            }
        };
        cerastream_core::jlog!(
            Info,
            "Start waited {:?} for discovery of {id}",
            began.elapsed()
        );
        result
    }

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
        let camera = if launch.owns_identity() {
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
