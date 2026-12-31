//! Release, launch and picture confirmation within a settings transaction.

use super::*;
use crate::engine::{
    capture_resilience::StartOrigin, change_policy::REASON_SESSION_VANISHED,
    mic_routes::BoundAudio, teardown::TeardownTimeout,
};
use gstreamer::prelude::{ElementExt, PadExt};

impl Session {
    /// The missing primary owns the preset, so a cover can open in automatic
    /// mode. Only its actual source caps can confirm a requested format.
    fn serving_format_is(&self, media: &str) -> bool {
        let mut legs = self.legs.iter();
        let source = legs
            .find(|leg| leg.is_capture && leg.id == self.active)
            .and_then(|leg| leg.elements.first());
        source
            .and_then(|source| source.static_pad("src"))
            .and_then(|pad| pad.current_caps())
            .is_some_and(|caps| caps.structure(0).is_some_and(|s| s.name() == media))
    }
}

impl Engine {
    /// One last producer inside the original rollback budget. Keep the camera
    /// pipeline (not a test pattern) so every absent place gets a rejoin recipe.
    pub(super) async fn restore_or_black<T>(
        &self,
        attempt: &str,
        mut prior: StartParams,
        binding: Option<Arc<BoundAudio>>,
        deadlines: ChangeDeadlines,
        mut decide: impl FnMut(&mut Inner, Outcome) -> T,
    ) -> Result<T, String> {
        let failure = match self
            .start_and_gate(
                attempt,
                prior.clone(),
                binding.clone(),
                deadlines,
                false,
                &mut decide,
            )
            .await
        {
            Ok(result) => return Ok(result),
            Err(reason) => reason,
        };
        self.inner
            .lock()
            .rebuild
            .stage("rollback_failed", "error", "", &failure);
        let eligible = |inner: &Inner| {
            inner.stop_ledger.change.is_open(attempt)
                && !inner.quarantined()
                && inner.rebuild.restoring
                && inner
                    .rebuild
                    .rollback_until
                    .is_some_and(|end| std::time::Instant::now() < end)
                && inner.rebuild.cameras.places().next().is_some()
        };
        if failure == REASON_TEARDOWN_TIMEOUT || !eligible(&self.inner.lock()) {
            return Err(failure);
        }
        self.teardown_for_change(deadlines)
            .await
            .map_err(|_| REASON_TEARDOWN_TIMEOUT.to_owned())?;
        {
            let mut inner = self.inner.lock();
            if !eligible(&inner) || !self.kept_capture.unrelated_free() {
                return Err(failure);
            }
            let rebuild = &mut inner.rebuild;
            rebuild.device_free = true;
            rebuild.main_alone = None;
            let layout = prior.composition.take().is_some();
            let pass = !layout
                && (rebuild.prior_passthrough
                    || prior.video_passthrough == Some(VideoPassthrough::On));
            rebuild.stands_in |= layout || pass;
            rebuild.stood_in |= layout || pass;
            rebuild.suspends_passthrough |= pass;
            prior.video_passthrough = Some(VideoPassthrough::Off);
            if prior.resolution.is_none() && prior.picture_shape.is_none() {
                prior.resolution.clone_from(&rebuild.prior_size);
            }
        }
        self.start_and_gate(attempt, prior, binding, deadlines, false, decide)
            .await
            .map_err(|error| {
                if error == REASON_TEARDOWN_TIMEOUT {
                    error
                } else {
                    format!("{failure}; standby: {error}")
                }
            })
    }

    /// Release the live session under the teardown deadline. Mirrors `stop`'s
    /// ordered unwind but publishes NO `Stopping`/`Idle` status: mid-transaction the
    /// stream is being REPLACED, not stopped, and a status flash would make every
    /// consumer render a stop that never happened.
    pub(super) async fn teardown_for_change(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<Instant, TeardownTimeout> {
        let deadline = self.begin_teardown(&mut self.inner.lock(), deadlines);
        self.teardown_until(deadline).await?;
        Ok(deadline)
    }

    pub(super) fn begin_teardown(&self, inner: &mut Inner, deadlines: ChangeDeadlines) -> Instant {
        let due = std::time::Instant::now() + deadlines.teardown();
        let deadline = inner.rebuild.limit(due).into();
        self.known_good.lock().forget_candidate();
        #[cfg(test)]
        if self
            .test_change_io
            .lock()
            .as_ref()
            .is_some_and(|io| !io.retire)
        {
            inner.current_params = None;
            let step = inner.holding_step();
            self.project(inner, StreamState::Idle, step);
            return deadline;
        }
        self.retire_session_locked(inner);
        deadline
    }

    /// Build → connect → PLAYING through the SAME proven start path (device
    /// handoff, audio-meter lease, control threads), then hold the result against
    /// the outcome gate. With `needs_camera`, standby cannot confirm settings.
    /// A delivering graph can stay Live without a confirmed camera.
    pub(super) async fn start_and_gate<T>(
        &self,
        attempt: &str,
        params: StartParams,
        binding: Option<Arc<BoundAudio>>,
        deadlines: ChangeDeadlines,
        needs_camera: bool,
        decide: impl FnOnce(&mut Inner, Outcome) -> T,
    ) -> Result<T, String> {
        #[cfg(test)]
        {
            let io = self.test_change_io.lock().clone();
            if let Some(io) = io {
                (io.start)(self, &params)?;
                return Ok(decide(&mut self.inner.lock(), Outcome::Proven));
            }
        }
        let origin = StartOrigin::Operator;
        let mut decide = Some(decide);
        let mut finish = |inner: &mut Inner, outcome| {
            if let Some(session) = &inner.session {
                session.trace_delivery(
                    "program_outcome_exit",
                    if outcome == Outcome::Proven {
                        "proven"
                    } else {
                        "live"
                    },
                );
            }
            if inner.rebuild.device_free {
                let session = inner.session.as_mut().ok_or(REASON_SESSION_VANISHED)?;
                self.spawn_audio(session);
            }
            if outcome == Outcome::Proven && !inner.rebuild.restoring {
                if let Some(media) = inner.rebuild.cover_format {
                    let session = inner.session.as_ref().ok_or(REASON_SESSION_VANISHED)?;
                    // A loss during launch can put an automatic leg on air even without a suspension.
                    let cover = inner.restores_layout_stand_in(&params)
                        || session.rebind.is_some()
                            && session.preset_owner().as_ref() != Some(&session.active);
                    if cover && !session.serving_format_is(media) {
                        return Err(format!(
                            "input-format-unsupported: '{}' is not sending {media}",
                            session.active
                        ));
                    }
                }
            }
            decide
                .take()
                .map(|install| install(inner, outcome))
                .ok_or_else(|| REASON_SESSION_VANISHED.to_string())
        };
        let mut next = params.clone();
        let mut failed_opens = std::collections::BTreeSet::new();
        loop {
            let started = self.start_locked(next, origin, binding.clone()).await;
            {
                let inner = self.inner.lock();
                if let Some(session) = &inner.session {
                    session.trace_delivery("program_outcome_enter", "waiting");
                } else if let Err(error) = &started {
                    inner
                        .rebuild
                        .stage("launch", "failed", &error.to_string(), "");
                }
            }
            let (reason, loss) = match started {
                Ok(_) => match self
                    .program_outcome(Some(attempt), deadlines, needs_camera, &mut finish)
                    .await
                {
                    Ok(result) => return result,
                    Err(reason) => {
                        let inner = self.inner.lock();
                        if let Some(session) = &inner.session {
                            session.trace_delivery(
                                "program_outcome_exit",
                                crate::engine::launch_watch::diagnostics::reason(&reason),
                            );
                        }
                        let loss = inner
                            .session
                            .as_ref()
                            .and_then(Session::rollback_camera_error);
                        (reason, loss)
                    }
                },
                Err(error) if self.retirement_deadline().is_some() => {
                    (error.to_string(), Some(error))
                }
                Err(error) => return Err(error.to_string()),
            };
            // A backup can fail at the same boundary as the original camera.
            // Only rollback has a deadline here; never replay the refused change.
            let Some(error @ EngineError::CaptureUnavailable { .. }) = loss else {
                return Err(reason);
            };
            let until = {
                let inner = self.inner.lock();
                let open = inner.stop_ledger.change.is_open(attempt) && !inner.rebuild.device_free;
                inner.rebuild.rollback_until.filter(|_| open)
            };
            let Some(until) = until else {
                return Err(reason);
            };
            // A stale row can send us back to exactly the same failed open.
            // Leave time for standby instead of spinning until rollback expires.
            if let EngineError::CaptureUnavailable { capture_causes, .. } = &error {
                if !capture_causes.is_empty()
                    && capture_causes
                        .iter()
                        .all(|c| failed_opens.contains(&c.device))
                {
                    return Err(reason);
                }
                failed_opens.extend(capture_causes.iter().map(|c| c.device.clone()));
            }
            next = match self.stand_in_for_rollback(&params, Some(&error)) {
                Some(stand_in) => stand_in,
                // A layout must choose its surviving camera, not replay both.
                None if params.composition.is_some() => return Err(reason),
                None => params.clone(),
            };
            self.teardown_for_change(deadlines)
                .await
                .map_err(|_| REASON_TEARDOWN_TIMEOUT.to_string())?;
            if std::time::Instant::now() >= until {
                return Err(reason);
            }
        }
    }
}
