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
    /// Release the live session under the teardown deadline. Mirrors `stop`'s
    /// ordered unwind but publishes NO `Stopping`/`Idle` status: mid-transaction the
    /// stream is being REPLACED, not stopped, and a status flash would make every
    /// consumer render a stop that never happened.
    pub(super) async fn teardown_for_change(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<Instant, TeardownTimeout> {
        let due = std::time::Instant::now() + deadlines.teardown();
        let deadline = self.inner.lock().rebuild.limit(due).into();
        self.known_good.lock().forget_candidate();
        #[cfg(test)]
        if self
            .test_change_io
            .lock()
            .as_ref()
            .is_some_and(|io| !io.retire)
        {
            let mut inner = self.inner.lock();
            inner.current_params = None;
            let step = inner.holding_step();
            self.project(&mut inner, StreamState::Idle, step);
            return Ok(deadline);
        }
        self.retire_session();
        self.teardown_until(deadline).await?;
        Ok(deadline)
    }

    /// Build → connect → PLAYING through the SAME proven start path (device
    /// handoff, audio-meter lease, control threads), then hold the result against
    /// the outcome gate. With `needs_camera`, a result with no camera playing fails.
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
        loop {
            let started = self.start_locked(next, origin, binding.clone()).await;
            let (reason, loss) = match started {
                Ok(_) => match self
                    .program_outcome(Some(attempt), deadlines, needs_camera, &mut finish)
                    .await
                {
                    Ok(result) => return result,
                    Err(reason) => {
                        let inner = self.inner.lock();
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
                let open = inner.stop_ledger.change.is_open(attempt);
                inner.rebuild.rollback_until.filter(|_| open)
            };
            let Some(until) = until else {
                return Err(reason);
            };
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
