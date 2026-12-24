//! Transfer idle inputs to the program before the graph's build budget starts.
use super::{
    preview_lease_error, record_operator_start, BoundAudio, Engine, EngineError, Launch,
    StartAttemptId, StartConnection, StartParams,
};
use crate::engine::{
    audio_meter::mode::{meter_mode_for, MeterMode},
    capture::{self, CaptureIntent},
    held_devices::{attachment_moved, camera_unavailable},
    output_size::{measure::StartCamera, needs_picture},
    runner::LifecycleGuard,
};
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{usb_attachment::UsbAttachment, DeviceKind, DiscoveredDevice};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const LISTING_WAIT: Duration = Duration::from_secs(2);

pub(super) struct Request {
    since: Instant,
    pick: Option<Box<DiscoveredDevice>>,
}

impl Request {
    pub(super) fn new(since: Instant) -> Self {
        Self { since, pick: None }
    }

    // A node-based open (e.g. MJPEG) needs the same protection as libuvc's
    // address selector. A short libuvc read can hide the node, not its USB port.
    pub(super) fn verify(&self, engine: &Engine) -> Result<(), EngineError> {
        let Some(camera) = &self.pick else {
            return Ok(());
        };
        let current = UsbAttachment::for_node(&capture::resolve::sysfs_root(), camera);
        if attachment_moved(camera)
            || (current.is_some() && current != camera.usb_attachment)
            || engine
                .device_registry_guard()
                .get(&camera.id)
                .is_some_and(|row| row.usb_attachment != camera.usb_attachment)
        {
            return Err(camera_unavailable(
                &camera.id,
                super::CaptureCause::SourceChanged,
                "changed during Start",
            ));
        }
        Ok(())
    }
}

pub(super) struct Inputs {
    // A preview or short libuvc open can hide the camera from discovery for the
    // remainder of Start. Retain its row until launch finishes or unwinds.
    _camera: Option<StartCamera>,
    pub audio_backend: AudioBackend,
    pub meter_mode: MeterMode,
}

impl Engine {
    fn unlisted_pick<'a>(&self, params: &'a StartParams) -> Option<(&'a str, PathBuf)> {
        let id = params.input_id.as_deref()?;
        let index = id.strip_prefix("/dev/video")?;
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if self.device_registry_guard().contains(id)
            || self.inner.lock().start_fenced()
            || self
                .preview_leg
                .present_device()
                .is_some_and(|d| d.id == id)
        {
            return None;
        }
        let intent = capture::capture_intent_from_pipeline(&params.pipeline).ok()?;
        if intent == CaptureIntent::TestPattern || capture::network_leg(intent).is_some() {
            return None;
        }
        let node =
            capture::resolve::sysfs_root().join(format!("sys/class/video4linux/video{index}"));
        node.is_dir().then_some((id, node))
    }

    /// Wait without lifecycle custody. The same Stop subscription covers the
    /// queue for the permit. Only the winner can install a camera at handoff.
    pub(super) async fn start_custody(
        &self,
        params: &StartParams,
        requested: Instant,
        attempt: Option<(&StartAttemptId, StartConnection)>,
    ) -> Result<(LifecycleGuard<'_>, Request), EngineError> {
        use crate::engine::output_size::measure::SLICE;

        let stop = self.stop_listing_wait.notified();
        let Some((id, node)) = self.unlisted_pick(params) else {
            return Ok((self.lifecycle.lock().await, Request::new(requested)));
        };
        let root = capture::resolve::sysfs_root();
        let picked = UsbAttachment::for_node(&root, &DiscoveredDevice::video(id, id));
        let end = requested + LISTING_WAIT;
        let began = Instant::now();
        #[cfg(test)]
        {
            let observer = self.listing_wait.lock().take();
            if let Some(send) = observer {
                send.send(attempt.map(|(id, _)| id.clone())).unwrap();
            }
        }
        tokio::pin!(stop);
        let check = || {
            self.lifecycle_jobs.check_open()?;
            if let Some((id, connection)) = attempt {
                self.inner.lock().reservations.check(id, connection)?;
            }
            Ok::<(), EngineError>(())
        };
        let camera = loop {
            let ended = Instant::now() >= end || !node.is_dir();
            {
                // Decide on one snapshot. An absent pick cannot be filled by
                // another publication during audio handoff.
                let registry = self.device_registry_guard();
                if let Some(row) = registry.get(id) {
                    break Ok(row.clone());
                }
                if ended {
                    break Err(
                        if registry.list().iter().any(|d| d.kind == DeviceKind::Video) {
                            EngineError::DeviceNotFound(id.into())
                        } else {
                            crate::engine::capture_rebind::no_capture_input()
                        },
                    );
                }
            }
            tokio::select! {
                biased;
                () = &mut stop => return Err(EngineError::StartCancelled),
                () = tokio::time::sleep_until((Instant::now() + SLICE).min(end).into()) => {}
            }
            check()?;
        };
        cerastream_core::jlog!(
            Info,
            "Start waited {:?} for discovery of {id}",
            began.elapsed()
        );
        let camera = camera?;
        let acquire = self.lifecycle.lock();
        tokio::pin!(acquire);
        let permit = loop {
            tokio::select! {
                biased;
                () = &mut stop => return Err(EngineError::StartCancelled),
                permit = &mut acquire => break permit,
                () = tokio::time::sleep(SLICE) => check()?,
            }
        };
        // Stop could have run between polling the notification and taking
        // a newly released permit in the same select.
        if stop.as_mut().enable() {
            return Err(EngineError::StartCancelled);
        }
        check()?;
        if !self.inner.lock().vacant() {
            return Err(EngineError::AlreadyStreaming);
        }
        if camera.usb_attachment != picked
            || UsbAttachment::for_node(&root, &camera) != picked
            || self
                .device_registry_guard()
                .get(id)
                .is_none_or(|row| row.usb_attachment != picked)
        {
            return Err(camera_unavailable(
                id,
                super::CaptureCause::SourceChanged,
                "changed during discovery",
            ));
        }
        Ok((
            permit,
            Request {
                since: requested,
                pick: Some(Box::new(camera)),
            },
        ))
    }

    pub(super) async fn handoff_inputs(
        &self,
        params: &mut StartParams,
        launch: Launch,
        scoped: bool,
        binding: Option<&BoundAudio>,
        request: &Request,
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
        let camera = if let Some(pick) = request.pick.as_deref() {
            Some(self.retain_start_camera(pick.clone()))
        } else if launch.owns_identity() {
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
            request
                .verify(self)
                .map_err(|error| self.fail_launch(error, None, launch))?;
            if let Err(error) = self.measure_released(params, launch, request.since).await {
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
        request
            .verify(self)
            .map_err(|error| self.fail_launch(error, None, launch))?;
        Ok(Inputs {
            _camera: camera,
            audio_backend,
            meter_mode,
        })
    }
}
