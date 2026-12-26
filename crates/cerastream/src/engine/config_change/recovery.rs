//! Choose from the cameras actually delivering the program, before retiring
//! the graph. Both attempts use that same view, even after a failed candidate.
use super::{merge_delta, ChangeConfigParams, EngineError, Inner, StartParams};
use crate::engine::{
    capture, capture_resilience::ActiveIntent, rate_adapt, SessionMode, STANDBY_LEG_ID,
};
use cerastream_ipc::events::{FailoverRatePolicy, TransitionKind};
use cerastream_ipc::messages::VideoPassthrough;

pub(super) struct Route {
    previous: StartParams,
    /// The camera of `previous` once a refused change is undone.
    goes_back_to: Option<String>,
    same_family: bool,
    keeps_pipeline: bool,
    restore_format: bool,
    previous_origin: Option<ActiveIntent>,
    preset_owner: Option<String>,
    rejoined: Option<(ActiveIntent, std::time::Instant)>,
    failover: Option<rate_adapt::AutomaticFailover>,
    recovering: bool,
    retain: bool,
    queued_backup: Option<StartParams>,
    pub(super) unconfirmed: bool,
    limit: Option<StartParams>,
    implicit: Option<String>,
    /// The operator's own camera, if the change ends the adaptation to the backup.
    back_to: Option<String>,
}

pub(super) fn select(
    inner: &Inner,
    delta: &ChangeConfigParams,
    cameras: &[cerastream_core::sources::DiscoveredDevice],
    proven: Option<&crate::engine::change_policy::KnownGoodTarget>,
) -> Result<Option<Route>, EngineError> {
    let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
    let running = inner
        .current_params
        .as_ref()
        .ok_or(EngineError::NotStreaming)?;
    let adapted = inner.adapted_backup().is_some();
    if session.active == STANDBY_LEG_ID
        && (adapted || session.rebind.is_some() || inner.intent.suspension.is_some())
    {
        // A test picture that did not start leaves black on air with every camera attached.
        let attached = session.legs.iter().any(|leg| leg.is_capture) && !adapted;
        let reason = if attached && inner.intent.suspension.is_none() {
            "the stream shows black; pick an input that plays and try again"
        } else {
            "no camera is available; try again when video returns"
        };
        return Err(EngineError::ParamsInvalid(reason.into()));
    }
    let Some(ctx) = &session.rebind else {
        return Ok(None);
    };
    if session.mode != SessionMode::Transcode
        || session.composition.is_some()
        || inner.intent.suspension.is_some() && !adapted
    {
        return Ok(None);
    }
    let unconfirmed = inner.intent.unconfirmed;
    let accepted = if unconfirmed {
        inner
            .intent
            .intended
            .as_ref()
            .ok_or(EngineError::NotStreaming)?
    } else {
        running
    };
    // Adaptation runs the backup on auto. Repeating the operator's pipeline
    // is not a request to open that backup in the picked camera's format.
    let saved = inner.intent.intended.as_ref().unwrap_or(accepted);
    let repeats_pipeline = delta.pipeline.as_ref() == Some(&saved.pipeline);
    let same_family = match delta.pipeline.as_deref() {
        None => true,
        Some(pipeline) => {
            pipeline == accepted.pipeline
                || repeats_pipeline
                || matches!(
                    capture::capture_intent_from_pipeline(pipeline)?,
                    capture::CaptureIntent::Auto
                )
        }
    } && delta.composition.as_ref().is_none_or(Option::is_none);
    let pick = delta.input_id.as_ref().and_then(|pick| pick.as_ref());
    if same_family {
        if let Some(id) = pick {
            // A rebuild may open a newly discovered camera. Only a pad switch
            // is restricted to legs already open on this graph.
            if !cameras.iter().any(|camera| camera.id == *id) {
                return Err(EngineError::DeviceNotFound(id.clone()));
            }
        }
    }
    let failover = session.automatic_failover.as_ref().filter(|event| {
        event.input_id == session.active
            && session
                .cameras
                .home_id()
                .is_some_and(|origin| origin != session.active)
    });
    let recovering = adapted || failover.is_some();
    let retain = recovering && same_family && delta.input_id.is_none();
    let (implicit, limit) = if unconfirmed {
        let good =
            proven.ok_or_else(|| EngineError::ParamsInvalid(super::REASON_NO_KNOWN_GOOD.into()))?;
        let implicit = good
            .params
            .input_id
            .clone()
            .filter(|_| accepted.input_id.is_none() && delta.input_id.is_none());
        let id = if retain {
            Some(&session.active)
        } else {
            delta
                .input_id
                .as_ref()
                .unwrap_or(&accepted.input_id)
                .as_ref()
                .or(implicit.as_ref())
        };
        if let Some(id) = id.filter(|_| same_family) {
            let camera = cameras
                .iter()
                .find(|d| d.id == *id)
                .ok_or_else(|| EngineError::DeviceNotFound(id.clone()))?;
            if ctx
                .capture_keys
                .get(id)
                .is_some_and(|key| *key != capture::orientation::identity(camera))
                || good.params.input_id.as_ref() == Some(id)
                    && good
                        .input_identity
                        .as_ref()
                        .is_some_and(|key| super::usb_identity_of(camera).as_ref() != Some(key))
            {
                return Err(EngineError::DeviceNotFound(id.clone()));
            }
        }
        let limit = if adapted && retain {
            let settled = inner
                .rate_adapt_projection
                .as_ref()
                .filter(|p| {
                    p.input_id.as_ref() == Some(&session.active)
                        && p.resolution.is_some()
                        && p.framerate.is_some()
                })
                .ok_or_else(|| EngineError::ParamsInvalid("missing settled backup mode".into()))?;
            Some(settled.clone())
        } else {
            None
        };
        (implicit, limit)
    } else {
        (None, None)
    };
    // The backup is asked for its own mode and what changes in it, the pick for all that the operator
    // set. If only the pick has that and works, the change is for that one.
    let back_to = if adapted && pick.is_none() && !unconfirmed {
        let next = merge_delta(&inner.intent.merge_base(running), delta);
        session.only_the_pick_has(&next, &merge_delta(running, delta))
    } else {
        None
    };
    let mut previous = running.clone();
    let mut goes_back_to = previous.input_id.clone();
    // switch-input changes the pad without rebuilding current_params.
    if session
        .legs
        .iter()
        .any(|leg| leg.is_capture && leg.id == session.active)
    {
        previous.input_id = Some(session.active.clone());
        goes_back_to = Some(session.goes_back_to(&previous).to_owned());
    }
    Ok(Some(Route {
        restore_format: delta.input_mode.is_none()
            && inner.rebuild.switched_preset.is_some()
            && saved.input_id.as_ref() == Some(&session.active)
            && running.pipeline == "auto"
            && running.input_mode.is_none()
            && needs_format_change(session, saved) == Some(true),
        goes_back_to,
        unconfirmed,
        limit,
        implicit,
        queued_backup: inner
            .intent
            .pending
            .as_ref()
            .filter(|r| r.is_quality_adaptation())
            .map(|r| r.projection.clone()),
        recovering,
        previous,
        same_family,
        // An explicit pipeline for a new pick or an unconfirmed trial is binding.
        keeps_pipeline: delta.pipeline.is_none()
            || repeats_pipeline && delta.input_id.is_none() && !unconfirmed,
        previous_origin: session.cameras.home(),
        preset_owner: if unconfirmed {
            // Only omitted capture settings inherit the proven owner. The
            // trial's active backup may now be the explicit destination,
            // even when a format is repeated or cleared.
            proven
                .filter(|_| {
                    delta.input_mode.is_none()
                        && delta.pipeline.is_none()
                        && delta.resolution.is_none()
                })
                .and_then(|good| good.mode_owner.clone())
        } else {
            session.preset_owner()
        },
        rejoined: session
            .cameras
            .pick_intent()
            .filter(|_| adapted)
            .and_then(|origin| Some((origin.clone(), *ctx.committed_at.get(&origin.id)?))),
        failover: failover.cloned(),
        retain: if unconfirmed {
            retain
        } else {
            recovering && same_family && pick.is_none() && back_to.is_none()
        },
        back_to: back_to.map(|own| own.id().to_owned()),
    }))
}

// A returned camera can be open in its default format beside the adapted
// backup. Do not let that temporary choice replace a format it offers.
fn needs_format_change(session: &crate::engine::Session, saved: &StartParams) -> Option<bool> {
    let camera = session.cameras.pick()?.camera()?;
    let ctx = session.rebind.as_ref()?;
    let current = ctx.codecs.get(&session.active)?;
    let build = ctx.builds.get(&session.active)?.leg_build();
    let kind = capture::resolve_input_kind_in_mode(
        capture::capture_intent_from_pipeline(&saved.pipeline).ok()?,
        camera,
        build.overrides,
        build.video,
        capture::requested_capture_mode(saved.input_mode).ok()?,
    )
    .ok()?;
    let media = capture::orientation::media(&kind)?;
    Some(
        capture::capture_input_codec_token(&kind)? != *current
            && camera.caps_summary.media_types.iter().any(|m| m == media),
    )
}

impl Route {
    /// The next graph keeps the backup on air, and the operator's pick stays.
    pub(super) fn stands_in(&self) -> bool {
        self.retain
    }

    /// The settings that run again if the change is refused.
    pub(super) fn goes_back_to(&self) -> StartParams {
        StartParams {
            input_id: self.goes_back_to.clone(),
            ..self.previous.clone()
        }
    }

    pub(super) fn is_recovering(&self) -> bool {
        self.recovering
    }
    // A pad switch changes the live input, not the leg's capture preset.
    // Keep its proven per-device negotiation when rebuilding the same leg.
    pub(super) fn mode_owner(&self, params: &StartParams) -> Option<String> {
        self.preset_owner
            .as_ref()
            .filter(|_| {
                if self.unconfirmed {
                    return self.same_family
                        && (self.retain || self.previous.input_id == params.input_id);
                }
                params.input_id == self.previous.input_id
                    && params.input_mode == self.previous.input_mode
                    && params.pipeline == self.previous.pipeline
            })
            .cloned()
    }

    pub(super) fn candidate(
        &mut self,
        delta: &ChangeConfigParams,
        intended: &mut StartParams,
    ) -> Result<StartParams, EngineError> {
        if !self.same_family {
            return Ok(intended.clone());
        }
        if self.back_to.is_some() {
            return Ok(StartParams {
                input_id: self.back_to.clone(),
                ..intended.clone()
            });
        }
        if self.unconfirmed {
            // A retained graph proves only what is connected, not a default
            // for omitted fields. Clamp a backup copy, never primary intent.
            let mut next = intended.clone();
            if self.retain {
                next.input_id.clone_from(&self.previous.input_id);
                next.video_passthrough = Some(VideoPassthrough::Off);
                if next.orientation_owner.is_some() && delta.input_mode.is_none() {
                    next.input_mode = None;
                }
                self.limit_backup(&mut next)?;
            } else if let Some(id) = &self.implicit {
                next.input_id = Some(id.clone());
            }
            self.update_queued_backup(&next, delta)?;
            return Ok(next);
        }
        if !self.retain {
            // Once a pick ends recovery, the working preset belongs to that
            // camera. A picture lock or a shape edit is not a capture request.
            if delta.resolution.is_none() {
                intended.resolution.clone_from(&self.previous.resolution);
                if delta.picture_shape.is_none() {
                    intended.locked_size.clone_from(&self.previous.locked_size);
                }
            }
            // Switch changes the active pad, not the preset that opened it.
            // Rebuild that pad as it ran without saving auto over the user's choice.
            let mut next = intended.clone();
            if next.input_id == self.previous.input_id
                && self.keeps_pipeline
                && !self.restore_format
            {
                next.pipeline.clone_from(&self.previous.pipeline);
                // Switch drops the format of the camera it left; do not bring that one back.
                if delta.input_mode.is_none() && next.input_mode.is_some() {
                    next.input_mode = self.previous.input_mode;
                }
            }
            return Ok(next);
        }

        // A temporary backup still has a separate future primary. Passthrough has one camera, so
        // that one could not come back.
        let mut next = merge_delta(&self.previous, delta);
        if self.keeps_pipeline {
            next.pipeline.clone_from(&self.previous.pipeline);
        }
        next.input_id.clone_from(&self.previous.input_id);
        next.video_passthrough = Some(VideoPassthrough::Off);
        if delta.picture_shape.is_some() || delta.resolution.is_some() {
            next.locked_size.clone_from(&intended.locked_size);
            // Adapt may already have lowered the running tier before this edit.
            if let Some(tier) = super::super::session::resolve_overrides(&next)?.resolution {
                super::super::output_size::limit_to_backup(&mut next, tier)?;
            }
        }
        self.update_queued_backup(&next, delta)?;
        Ok(next)
    }

    fn update_queued_backup(
        &mut self,
        next: &StartParams,
        delta: &ChangeConfigParams,
    ) -> Result<(), EngineError> {
        if let Some(queued) = &mut self.queued_backup {
            let mut backup = limited(next, queued)?;
            // Before adaptation the running preset still belongs to the picked camera.
            // Only an explicit edit changes the backup's own format.
            if self.keeps_pipeline {
                backup.pipeline.clone_from(&queued.pipeline);
            }
            if delta.input_mode.is_none() {
                backup.input_mode = queued.input_mode;
            }
            *queued = backup;
        }
        Ok(())
    }

    pub(super) fn limit_backup(&self, next: &mut StartParams) -> Result<(), EngineError> {
        if let Some(limit) = &self.limit {
            if !super::super::output_size::needs_picture(next) {
                *next = limited(next, limit)?;
            }
        }
        Ok(())
    }

    pub(super) fn settle(&self, inner: &mut Inner, applied: Option<(StartParams, &StartParams)>) {
        if let Some((intended, projection)) = applied {
            if !self.retain {
                inner.intent.set_intended(intended, projection);
                inner.settle_deviation(None, 0);
                return;
            }
            inner.intent.projection_diverged = true;
            // A queued request belongs to the settings that just won the gate.
            if let Some(request) = inner.intent.pending.as_mut() {
                if request.kind == TransitionKind::Restore {
                    request.projection = intended.clone();
                    request
                        .projection
                        .input_id
                        .clone_from(&request.restore_input_id);
                } else if request.is_quality_adaptation() {
                    if inner.failover_rate_policy != FailoverRatePolicy::Adapt {
                        inner.intent.pending = None;
                    } else if let Some(backup) = &self.queued_backup {
                        request.projection.clone_from(backup);
                    }
                }
            }
            inner.intent.intended = Some(intended);
            inner.rate_adapt_projection = Some(
                inner
                    .intent
                    .pending
                    .as_ref()
                    .filter(|r| r.kind == TransitionKind::Adapt)
                    .map_or_else(|| projection.clone(), |r| r.projection.clone()),
            );
        }
        if let Some(request) = &mut inner.intent.pending {
            request.generation = inner.counter;
        }
        if let Some(session) = inner.session.as_mut() {
            // A settings rebuild is not another physical reconnect. Only
            // continue the dwell if this is still the same live primary.
            if let (Some((origin, since)), Some(ctx)) = (&self.rejoined, session.rebind.as_mut()) {
                if session
                    .legs
                    .iter()
                    .any(|leg| leg.is_capture && leg.id == origin.id)
                    && session.cameras.identity(&origin.id) == origin.stable_id
                {
                    ctx.committed_at.insert(origin.id.clone(), *since);
                }
            }
            if let Some(failover) = &self.failover {
                session.automatic_failover = Some(failover.clone());
                let origin = self.previous_origin.as_ref().map(|own| own.id.as_str());
                session.cameras.set_home(origin);
                if let Some(origin) = origin {
                    rate_adapt::count_as_back(session, origin);
                }
            }
        }
    }
}

fn limited(next: &StartParams, limit: &StartParams) -> Result<StartParams, EngineError> {
    let mode = super::super::session::resolve_overrides(limit)?;
    let mut backup = next.clone();
    if let Some(tier) = mode.resolution {
        let requested = super::super::session::resolve_overrides(next)?.resolution;
        if requested.is_none_or(|r| r.dims().0 > tier.dims().0) {
            backup.resolution.clone_from(&limit.resolution);
            super::super::output_size::limit_to_backup(&mut backup, tier)?;
        }
    }
    if let Some(max) = limit.framerate {
        backup.framerate = Some(backup.framerate.map_or(max, |fps| fps.min(max)));
    }
    Ok(backup)
}
