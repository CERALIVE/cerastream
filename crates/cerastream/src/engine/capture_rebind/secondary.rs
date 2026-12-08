use cerastream_ipc::error::CaptureCause;
use gstreamer::prelude::*;

use crate::engine::capture::{prepare_capture_leg, CaptureLegSpecError, PreparedCaptureLeg};
use crate::engine::composition::{
    secondary_capture_unavailable, secondary_unavailable, ChangeFailure, Restoration,
    SECONDARY_PAD_INDEX,
};

use super::rejoin::{prepare_switch, record_attached};
use super::{
    bus_error, capture_video_devices, probe_capture_leg_spec, CaptureLegTarget, Engine,
    EngineError, Event, LegReadiness, RebindJob, Session, REBIND_PROBE_TIMEOUT,
};

/// A probed replacement not yet enrolled in the live pipeline.
pub(in crate::engine) struct PreparedSecondary {
    job: RebindJob,
    leg: PreparedCaptureLeg,
}

impl Engine {
    pub(in crate::engine) fn prepare_composition_secondary(
        &self,
        input_id: &str,
        alpha: Option<f64>,
    ) -> Result<Option<PreparedSecondary>, EngineError> {
        let device = capture_video_devices(&self.device_registry_guard())
            .into_iter()
            .find(|device| device.id == input_id)
            .ok_or_else(|| secondary_unavailable(input_id))?;
        let job = {
            let inner = self.inner.lock();
            if inner.operator_stop_matched() {
                return Err(EngineError::StartCancelled);
            }
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let composition = session
                .composition
                .as_ref()
                .ok_or_else(|| EngineError::ParamsInvalid("composition is not active".into()))?;
            if composition.secondary_input_id == input_id {
                return Ok(None);
            }
            let route_id = composition.secondary_input_id.clone();
            let build = session
                .rebind
                .as_ref()
                .and_then(|context| context.snapshot_build(&route_id))
                .ok_or_else(|| {
                    EngineError::Internal("composition secondary has no rebind route".into())
                })?
                .with_selected(input_id.to_string());
            let target = CaptureLegTarget::Compositor {
                element: composition.element.clone(),
                pad_index: SECONDARY_PAD_INDEX,
                alpha,
                rectangle: session
                    .capture_targets
                    .get(&route_id)
                    .and_then(CaptureLegTarget::rectangle),
            };
            RebindJob {
                session_id: session.session_id.clone(),
                device,
                pipeline: session.pipeline.clone(),
                target,
                build,
                source_mode: None,
                route_id,
                index: SECONDARY_PAD_INDEX as usize,
            }
        };

        #[cfg(test)]
        {
            let barrier = self.layout_probe_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                let _ = entered.send(());
                let _ = resume.recv_timeout(std::time::Duration::from_secs(5));
            }
        }
        // A camera whose earlier close is still unconfirmed is not opened again,
        // read before the spec (it may read the device: HDMI timings) and the probe.
        let held = || {
            self.camera_held(&job.device)
                .then(|| secondary_capture_unavailable(&job.device.id, CaptureCause::DeviceBusy))
        };
        if let Some(busy) = held() {
            return Err(busy);
        }
        #[cfg(test)]
        let spec = self.layout_test_spec.lock().take();
        #[cfg(not(test))]
        let spec = None;
        let spec = match spec.map_or_else(
            || bus_error::named_capture_leg_spec(&job.build.leg_build(), &job.device),
            Ok,
        ) {
            Ok(spec) => spec,
            Err(CaptureLegSpecError::Unavailable(cause)) => {
                return Err(secondary_capture_unavailable(&job.device.id, cause));
            }
            Err(CaptureLegSpecError::Engine(error)) => return Err(error),
        };
        if self.inner.lock().operator_stop_matched() {
            return Err(EngineError::StartCancelled);
        }
        if let Some(busy) = held() {
            return Err(busy);
        }
        let leg =
            match probe_capture_leg_spec(&spec, REBIND_PROBE_TIMEOUT, Some(&self.kept_capture))? {
                LegReadiness::Playable => prepare_capture_leg(&spec)?,
                LegReadiness::Unavailable(cause) => {
                    return Err(secondary_capture_unavailable(&job.device.id, cause));
                }
            };
        Ok(Some(PreparedSecondary { job, leg }))
    }
}

impl PreparedSecondary {
    /// Enrol the replacement in the old secondary's place, then `write_layout`.
    /// A failure says what it left of the old camera's link: never moved,
    /// relinked, or not relinked.
    pub(in crate::engine) fn commit(
        self,
        session: &mut Session,
        kept: &crate::engine::mic_routes::CaptureRelease,
        write_layout: impl FnOnce(&mut Session) -> Result<(), EngineError>,
    ) -> Result<Vec<Event>, ChangeFailure> {
        let Self { job, leg } = self;
        if session.session_id != job.session_id {
            return Err(EngineError::NotStreaming.into());
        }
        let mut switch = prepare_switch(session, &job)
            .map_err(|e| EngineError::Internal(format!("composition secondary refused: {e}")))?;
        let old_pad = session
            .legs
            .iter()
            .find(|leg| leg.id == job.route_id)
            .map(|leg| leg.sink_pad.clone());
        let old_peer = old_pad.as_ref().and_then(gstreamer::Pad::peer);
        let reused = old_pad.is_some();
        // An unlinked push would stop the old camera's streaming task before
        // rollback had a chance to restore the peer. That task owns its pad's
        // stream lock while it runs, so its next push is held at the pad
        // instead: nothing here waits on the camera under `inner`.
        let old_stream = old_peer.as_ref().map(HeldPush::at);
        let mut relinked = Restoration::NeverChanged;
        let attached = if let Some(pad) = &old_pad {
            leg.attach_with(&job.pipeline, |tail| {
                if let Some(old) = &old_peer {
                    old.unlink(pad)
                        .map_err(|e| EngineError::Internal(format!("unlink old secondary: {e}")))?;
                }
                if let Err(error) = tail.link(pad) {
                    relinked = relink(old_peer.as_ref(), pad);
                    return Err(EngineError::Internal(format!(
                        "link replacement secondary: {error}"
                    )));
                }
                Ok(pad.clone())
            })
        } else {
            leg.attach(&job.pipeline, &job.target, job.index)
        };
        let leg = attached.map_err(|error| ChangeFailure {
            reason: error.to_string(),
            restoration: relinked,
        })?;
        let started = leg
            .elements
            .iter()
            .rev()
            .try_for_each(|element| {
                element
                    .sync_state_with_parent()
                    .map_err(|e| EngineError::Internal(format!("start composition secondary: {e}")))
            })
            .and_then(|()| write_layout(session));
        if let Err(error) = started {
            if let Some(peer) = leg.sink_pad.peer() {
                let _ = peer.unlink(&leg.sink_pad);
            }
            if !reused {
                job.target.release_pad(&leg.sink_pad);
            }
            let restoration = relink(old_peer.as_ref(), &leg.sink_pad);
            drop(old_stream);
            for element in &leg.elements {
                kept.close(element);
                let _ = job.pipeline.remove(element);
            }
            return Err(ChangeFailure {
                reason: error.to_string(),
                restoration,
            });
        }
        session.remove_capture_leg(&job.route_id, !reused, Some(kept));
        if let Some(held) = old_stream {
            held.until_closed();
        }
        let _ = switch.source_lost(&job.route_id);
        session.switch_engine = switch;
        let mut notices = Vec::new();
        record_attached(&mut notices, session, &job, leg);
        Ok(notices)
    }
}

/// The old camera's next push, held at its pad until this is dropped.
struct HeldPush(gstreamer::Pad, Option<gstreamer::PadProbeId>);

impl HeldPush {
    fn at(pad: &gstreamer::Pad) -> Self {
        let probe = pad.add_probe(gstreamer::PadProbeType::BLOCK_DOWNSTREAM, |_pad, _info| {
            #[cfg(test)]
            if matches!(_info.data, Some(gstreamer::PadProbeData::Buffer(_))) {
                reached_held(_pad);
            }
            gstreamer::PadProbeReturn::Ok
        });
        Self(pad.clone(), probe)
    }

    /// Never let it into the unlinked pad: the old camera's close flushes it.
    fn until_closed(mut self) {
        self.1 = None;
    }
}

impl Drop for HeldPush {
    fn drop(&mut self) {
        if let Some(probe) = self.1.take() {
            self.0.remove_probe(probe);
        }
    }
}

/// Test seam: signal once a buffer reaches this held pad, just before it parks.
#[cfg(test)]
pub(in crate::engine) static PUSH_HELD: parking_lot::Mutex<
    Vec<(gstreamer::Pad, tokio::sync::oneshot::Sender<()>)>,
> = parking_lot::Mutex::new(Vec::new());

#[cfg(test)]
fn reached_held(pad: &gstreamer::Pad) {
    let reached = {
        let mut held = PUSH_HELD.lock();
        held.iter()
            .position(|(at, _)| at == pad)
            .map(|index| held.remove(index).1)
    };
    if let Some(reached) = reached {
        let _ = reached.send(());
    }
}

/// Put the old secondary's link back; only a link that succeeded is restored.
fn relink(old: Option<&gstreamer::Pad>, sink: &gstreamer::Pad) -> Restoration {
    #[cfg(test)]
    if crate::engine::composition::relink_refused(sink) {
        return Restoration::NotRestored(
            "composition secondary link not restored: injected relink refusal".into(),
        );
    }
    match old.map(|old| old.link(sink)) {
        Some(Err(error)) => {
            Restoration::NotRestored(format!("composition secondary link not restored: {error}"))
        }
        Some(Ok(_)) | None => Restoration::Restored,
    }
}
