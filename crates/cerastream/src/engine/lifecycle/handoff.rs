//! Transfer idle inputs to the program before the graph's build budget starts.
use super::{
    preview_lease_error, record_operator_start, BoundAudio, CaptureCause, Engine, EngineError,
    Inner, Launch, StartAttemptId, StartConnection, StartParams,
};
use crate::engine::{
    audio_meter::mode::{meter_mode_for, MeterMode},
    capture::{capture_intent_from_pipeline, network_leg, resolve::sysfs_root, CaptureIntent},
    held_devices::{attachment_moved, camera_unavailable, keep_name, listed_as, Closed},
    output_size::{measure::SLICE, needs_picture},
    runner::LifecycleGuard,
};
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{usb_attachment::UsbAttachment, DeviceKind, DiscoveredDevice};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// From the request, for discovery to list a camera the kernel already has.
const LISTING_WAIT: Duration = Duration::from_secs(2);

/// A camera a fresh Start names, as the unit it was when Start was asked. Its node
/// number can pass to another camera before the program opens it.
pub(in crate::engine) struct Pick {
    pub(in crate::engine) row: DiscoveredDevice,
    /// Discovery's own row. Until it lists the camera only the kernel's unit is known.
    pub(in crate::engine) listed: bool,
    /// This engine has just closed the camera, so the row is what it knew of it.
    pub(in crate::engine) closed: bool,
}

/// A Start's hold on its picks, and on the cameras it can close again before the stream has
/// them, until its launch finishes or unwinds.
pub(super) struct Picks(Arc<parking_lot::Mutex<Inner>>, Closed);

impl Drop for Picks {
    fn drop(&mut self) {
        self.0.lock().start_picks.clear();
        self.1.done();
    }
}

impl Inner {
    /// Whether `row` is not another camera on the node of one this Start picked.
    pub(in crate::engine) fn still_picked(&self, row: &DiscoveredDevice) -> bool {
        self.start_picks
            .iter()
            .all(|pick| pick.row.id != row.id || pick.row.usb_attachment == row.usb_attachment)
    }
}

fn kernel_has(id: &str) -> bool {
    id.strip_prefix("/dev/video")
        .is_some_and(|number| number.parse::<u32>().is_ok())
        && sysfs_root()
            .join("sys/class/video4linux")
            .join(id.trim_start_matches("/dev/"))
            .is_dir()
}

pub(super) struct Inputs {
    pub audio_backend: AudioBackend,
    pub meter_mode: MeterMode,
}

impl Engine {
    /// The cameras `params` names that can be told apart. A name nobody has yet, or
    /// whose listed unit had already left, is whatever discovery lists when the graph
    /// is built. While an earlier stream holds the engine, an unlisted camera is not
    /// worth a wait. The other answer is every camera that is here, under the names the picks
    /// use.
    fn picks(&self, params: &StartParams) -> (Vec<Pick>, Vec<DiscoveredDevice>) {
        let open = self.listed_devices();
        let mut present = self.with_closed(open.clone());
        let opens_a_camera = capture_intent_from_pipeline(&params.pipeline).is_ok_and(|intent| {
            intent != CaptureIntent::TestPattern && network_leg(intent).is_none()
        });
        if !opens_a_camera {
            return (Vec::new(), present);
        }
        let fenced = self.inner.lock().start_fenced();
        let second = params.composition.as_ref().map(|c| &c.secondary_input_id);
        let named = params.input_id.iter().chain(second);
        let picks = named
            .filter_map(|id| {
                keep_name(&mut present, id);
                let mut cameras = present.iter().filter(|row| row.kind == DeviceKind::Video);
                if let Some(row) = cameras.find(|row| row.id == *id) {
                    let closed = listed_as(row, &open.iter().collect::<Vec<_>>()).is_none();
                    return (!attachment_moved(row)).then(|| Pick {
                        row: row.clone(),
                        listed: !closed || fenced,
                        closed,
                    });
                }
                (!fenced && kernel_has(id)).then(|| {
                    let mut row = DiscoveredDevice::video(id, id);
                    row.usb_attachment = UsbAttachment::for_node(&sysfs_root(), &row);
                    Pick {
                        row,
                        listed: false,
                        closed: false,
                    }
                })
            })
            .collect();
        (picks, present)
    }

    /// Lifecycle custody for a fresh Start, with its picks held to the cameras they
    /// were at `requested`. Discovery is awaited without custody, so other requests go
    /// on, and a Stop ends that wait and the queue for custody after it.
    pub(super) async fn start_custody(
        &self,
        params: &StartParams,
        requested: Instant,
        attempt: Option<(&StartAttemptId, StartConnection)>,
    ) -> Result<(LifecycleGuard<'_>, Picks), EngineError> {
        let stops = self.inner.lock().untargeted_stops;
        if self.kept_capture.recovering() {
            return Err(EngineError::Internal(
                "device release overdue; waiting for service recovery".into(),
            ));
        }
        // The wait can outlast the record of a camera that was closed just before.
        let (mut picks, before) = self.picks(params);
        let custody = if picks.iter().all(|pick| pick.listed) {
            self.lifecycle.lock().await
        } else {
            let check = || {
                self.lifecycle_jobs.check_open()?;
                let mut inner = self.inner.lock();
                if let Some((id, connection)) = attempt {
                    inner.reservations.check(id, connection)?;
                }
                if inner.untargeted_stops != stops {
                    return Err(EngineError::StartCancelled);
                }
                Ok(())
            };
            #[cfg(test)]
            {
                let observer = self.listing_wait.lock().take();
                if let Some(observer) = observer {
                    observer.send(attempt.map(|(id, _)| id.clone())).unwrap();
                }
            }
            let ended = async {
                loop {
                    if let Err(error) = check() {
                        break error;
                    }
                    tokio::time::sleep(SLICE).await;
                }
            };
            let custody = tokio::select! {
                biased;
                error = ended => return Err(error),
                custody = async {
                    self.await_listing(&mut picks, requested + LISTING_WAIT).await;
                    self.lifecycle.lock().await
                } => custody,
            };
            check()?;
            custody
        };
        let closed = Closed::since(before, &self.present_devices());
        {
            let mut inner = self.inner.lock();
            // Serialize with a watchdog sample that began just before custody.
            if self.kept_capture.recovering() {
                return Err(EngineError::Internal(
                    "device release overdue; waiting for service recovery".into(),
                ));
            }
            inner.start_picks = picks;
            *inner.closed.lock() = closed.clone();
        }
        Ok((custody, Picks(Arc::clone(&self.inner), closed)))
    }

    /// Until each pick is listed, its node is gone, or `until`: a pick not listed by
    /// then gets the error of whichever step looks for it. One this engine has just closed
    /// has no node for a moment and can get another number. It is opened by its record if
    /// discovery is late.
    async fn await_listing(&self, picks: &mut [Pick], until: Instant) {
        let began = Instant::now();
        loop {
            for pick in picks.iter_mut().filter(|pick| !pick.listed) {
                let registry = self.device_registry_guard();
                let row = if pick.closed {
                    listed_as(&pick.row, &registry.list())
                } else {
                    registry
                        .get(&pick.row.id)
                        .filter(|row| row.kind == DeviceKind::Video)
                };
                if let Some(row) = row {
                    // Still the unit that was picked, whatever discovery found there.
                    let usb_attachment = pick.row.usb_attachment.take();
                    pick.row = DiscoveredDevice {
                        id: pick.row.id.clone(),
                        usb_attachment,
                        ..row.clone()
                    };
                    pick.listed = true;
                }
            }
            let mut unlisted = picks.iter().filter(|pick| !pick.listed);
            let comes = |pick: &Pick| {
                kernel_has(&pick.row.id) || pick.closed && !attachment_moved(&pick.row)
            };
            if Instant::now() >= until || !unlisted.any(comes) {
                break;
            }
            tokio::time::sleep_until((Instant::now() + SLICE).min(until).into()).await;
        }
        picks.iter_mut().for_each(|pick| pick.listed |= pick.closed);
        cerastream_core::jlog!(Info, "Start waited {:?} for discovery", began.elapsed());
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
        if launch.owns_identity() {
            self.keep_start_camera(params);
        }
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
        // With its pick gone, a Start must not open the other cameras either.
        let left = self.inner.lock().start_picks.iter().any(|pick| {
            pick.listed
                && params.input_id.as_ref() == Some(&pick.row.id)
                && attachment_moved(&pick.row)
        });
        if let Some(id) = params.input_id.as_deref().filter(|_| left) {
            let error = camera_unavailable(id, CaptureCause::SourceChanged, "changed during Start");
            return Err(self.fail_launch(error, None, launch));
        }
        Ok(Inputs {
            audio_backend,
            meter_mode,
        })
    }
}
