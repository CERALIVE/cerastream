use gstreamer::prelude::*;

use crate::engine::capture::{prepare_capture_leg, CaptureLegSpecError, PreparedCaptureLeg};
use crate::engine::composition::{
    secondary_capture_unavailable, secondary_unavailable, SECONDARY_PAD_INDEX,
};

use super::{
    bus_error, capture_video_devices, commit_attached, discard_realized_leg,
    probe_capture_leg_spec, CaptureLegTarget, Engine, EngineError, Event, LegReadiness, RebindJob,
    Session, REBIND_PROBE_TIMEOUT,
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
        let job =
            {
                let inner = self.inner.lock();
                if inner.operator_stop_matched() {
                    return Err(EngineError::StartCancelled);
                }
                let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
                let composition = session.composition.as_ref().ok_or_else(|| {
                    EngineError::ParamsInvalid("composition is not active".into())
                })?;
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
                    rectangle: session.capture_targets.get(&route_id).and_then(
                        |target| match target {
                            CaptureLegTarget::Compositor { rectangle, .. } => *rectangle,
                            CaptureLegTarget::Switch(_) => None,
                        },
                    ),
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
        let spec = match bus_error::named_capture_leg_spec(&job.build.leg_build(), &job.device) {
            Ok(spec) => spec,
            Err(CaptureLegSpecError::Unavailable(cause)) => {
                return Err(secondary_capture_unavailable(&job.device.id, cause));
            }
            Err(CaptureLegSpecError::Engine(error)) => return Err(error),
        };
        if self.inner.lock().operator_stop_matched() {
            return Err(EngineError::StartCancelled);
        }
        let leg = match probe_capture_leg_spec(&spec, REBIND_PROBE_TIMEOUT, None)? {
            LegReadiness::Playable => prepare_capture_leg(&spec)?,
            LegReadiness::Unavailable(cause) => {
                return Err(secondary_capture_unavailable(&job.device.id, cause));
            }
        };
        Ok(Some(PreparedSecondary { job, leg }))
    }
}

impl PreparedSecondary {
    pub(in crate::engine) fn commit(
        self,
        session: &mut Session,
    ) -> Result<Vec<Event>, EngineError> {
        let Self { job, leg } = self;
        if session.session_id != job.session_id {
            return Err(EngineError::NotStreaming);
        }
        session.degrade_capture_leg(&job.route_id);
        let leg = leg.attach(&job.pipeline, &job.target, job.index)?;
        for element in leg.elements.iter().rev() {
            if let Err(error) = element.sync_state_with_parent() {
                discard_realized_leg(&job.pipeline, &job.target, Some(leg));
                return Err(EngineError::Internal(format!(
                    "start composition secondary: {error}"
                )));
            }
        }
        let mut notices = Vec::new();
        if let Err(leg) = commit_attached(&mut notices, session, &job, leg) {
            discard_realized_leg(&job.pipeline, &job.target, Some(leg));
            return Err(EngineError::Internal(
                "composition secondary refused".into(),
            ));
        }
        Ok(notices)
    }
}
