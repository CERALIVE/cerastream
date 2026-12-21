//! Choose from the cameras actually delivering the program, before retiring
//! the graph. Both attempts use that same view, even after a failed candidate.
use super::{merge_delta, ChangeConfigParams, EngineError, Inner, StartParams};
use crate::engine::{
    capture, capture_resilience::ActiveIntent, rate_adapt, SessionMode, STANDBY_LEG_ID,
};
use cerastream_ipc::events::{FailoverRatePolicy, TransitionKind};

pub(super) struct Route {
    pub previous: StartParams,
    destination: Option<String>,
    previous_origin: Option<ActiveIntent>,
    rejoined: Option<(ActiveIntent, std::time::Instant)>,
    failover: Option<rate_adapt::AutomaticFailover>,
    recovering: bool,
    retain: bool,
    queued_backup: Option<StartParams>,
}

pub(super) fn select(
    inner: &Inner,
    delta: &ChangeConfigParams,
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
        return Err(EngineError::ParamsInvalid(
            "no camera is available; try again when video returns".into(),
        ));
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
    let same_family = match delta.pipeline.as_deref() {
        None => true,
        Some(pipeline) => {
            pipeline == running.pipeline
                || matches!(
                    capture::capture_intent_from_pipeline(pipeline)?,
                    capture::CaptureIntent::Auto
                )
        }
    } && delta.composition.as_ref().is_none_or(Option::is_none);
    let pick = delta.input_id.as_ref().and_then(|pick| pick.as_ref());
    if same_family {
        if let Some(id) = pick {
            if !session
                .legs
                .iter()
                .any(|leg| leg.is_capture && leg.id == *id)
            {
                return Err(EngineError::DeviceNotFound(id.clone()));
            }
        }
    }
    let recovering = adapted || session.automatic_failover.is_some();
    let mut previous = running.clone();
    if recovering {
        previous.input_id = Some(session.active.clone());
        if previous.locked_size.is_none() && previous.resolution.is_none() {
            previous.resolution = Some(session.encode_resolution.clone());
        }
    }
    Ok(Some(Route {
        queued_backup: inner
            .intent
            .pending
            .as_ref()
            .filter(|r| r.is_quality_adaptation())
            .map(|r| r.projection.clone()),
        recovering,
        previous,
        destination: same_family.then(|| pick.cloned().unwrap_or_else(|| session.active.clone())),
        previous_origin: ctx.operator_active.clone(),
        rejoined: inner
            .rate_adapt_origin
            .as_ref()
            .and_then(|origin| Some((origin.clone(), *ctx.committed_at.get(&origin.id)?))),
        failover: session.automatic_failover.clone(),
        retain: recovering && same_family && pick.is_none(),
    }))
}

impl Route {
    pub(super) fn is_recovering(&self) -> bool {
        self.recovering
    }
    // In the five-second dwell the active camera still needs its own
    // (smaller) source mode, not the missing primary's requested preset.
    pub(super) fn mode_owner(&self, rollback: bool) -> Option<String> {
        self.failover.as_ref()?;
        self.previous_origin
            .as_ref()
            .filter(|_| rollback || self.retain)
            .map(|origin| origin.id.clone())
    }

    pub(super) fn candidate(
        &mut self,
        delta: &ChangeConfigParams,
        intended: &mut StartParams,
    ) -> Result<StartParams, EngineError> {
        let Some(destination) = &self.destination else {
            return Ok(intended.clone());
        };
        let mut next = if self.retain {
            merge_delta(&self.previous, delta)
        } else {
            intended.clone()
        };
        if delta.picture_shape.is_some() || delta.resolution.is_some() {
            next.locked_size.clone_from(&intended.locked_size);
        } else if !self.retain {
            intended.locked_size.clone_from(&self.previous.locked_size);
            next.locked_size.clone_from(&self.previous.locked_size);
            if self.previous.locked_size.is_none() {
                next.resolution.clone_from(&self.previous.resolution);
            }
        }
        if self.retain || delta.input_id.is_some() {
            next.input_id = Some(destination.clone());
        }
        if let Some(queued) = self.queued_backup.as_mut().filter(|_| self.retain) {
            let mode = super::super::session::resolve_overrides(queued)?;
            let mut backup = next.clone();
            if let Some(tier) = mode.resolution {
                let requested = super::super::session::resolve_overrides(&next)?.resolution;
                if requested.is_none_or(|r| r.dims().0 > tier.dims().0) {
                    backup.resolution.clone_from(&queued.resolution);
                    super::super::output_size::limit_to_backup(&mut backup, tier)?;
                }
            }
            if let Some(max) = queued.framerate {
                backup.framerate = Some(backup.framerate.map_or(max, |fps| fps.min(max)));
            }
            *queued = backup;
        }
        Ok(next)
    }

    pub(super) fn settle(&self, inner: &mut Inner, applied: Option<(StartParams, &StartParams)>) {
        if let Some((intended, projection)) = applied {
            if !self.retain {
                inner.intent.set_intended(intended, projection);
                inner.rate_adapt_restore_pending = false;
                inner.rate_adapt_projection = None;
                inner.rate_adapt_origin = None;
                inner.rate_adapt_dwell = None;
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
                    && ctx.identities.get(&origin.id) == Some(&origin.stable_id)
                {
                    ctx.committed_at.insert(origin.id.clone(), *since);
                }
            }
            if let Some(failover) = &self.failover {
                session.automatic_failover = Some(failover.clone());
                if let Some(ctx) = &mut session.rebind {
                    ctx.operator_active.clone_from(&self.previous_origin);
                }
                if let Some(origin) = &self.previous_origin {
                    rate_adapt::preserve_route(origin, session);
                }
            }
        }
    }
}
