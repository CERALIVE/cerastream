//! Stream exits: the untargeted Stop, current-stream retirement, and the
//! legacy `stop` body.

use super::*;

impl Engine {
    pub(in crate::engine) async fn stop_untargeted(&self) -> Result<StopResult, EngineError> {
        let target = {
            #[cfg(test)]
            let witness = self.stop_lock_entry_for_test();
            let mut inner = self.inner.lock();
            #[cfg(test)]
            if let Some(witness) = witness {
                witness.report(self, &inner);
            }
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            inner.cancel_capture_transition();
            let target = inner.current_stream().map(|(id, _)| id);
            inner.record_untargeted_stop();
            self.publish_authority(&inner);
            target
        };
        // Serialize against an in-flight start() for this whole call so we never
        // no-op on the transient Starting/session:None state and orphan the late
        // start's session (C2). Held until stop returns. A config change holds the
        // SAME mutex for its whole transaction, so a stop issued mid-change queues
        // behind it and resolves within the declared worst-case bound.
        let _lifecycle = self.lifecycle.lock().await;
        let (owner, active) = {
            // Name the stream this Stop actually ends: one may have claimed the
            // engine while it waited. The first recorded cause still wins.
            let mut inner = self.inner.lock();
            if target
                .as_ref()
                .is_some_and(|id| !inner.is_current_stream(id))
            {
                return Ok(StopResult {
                    state: inner.state,
                    attempt_id: None,
                    outcome: None,
                });
            }
            inner.record_untargeted_stop();
            self.publish_authority(&inner);
            match inner.attempt_owner.as_ref() {
                Some(owner) => (Some(Arc::clone(owner)), true),
                None => (
                    inner
                        .retiring
                        .as_ref()
                        .and_then(|r| r.attempt_owner())
                        .cloned(),
                    false,
                ),
            }
        };
        #[cfg(test)]
        crate::engine::meter_bridge::seam::yielded(&self.audio_meter).await;
        if let Some(owner) = owner {
            if active {
                self.retire_scoped_stream();
            }
            self.settle_scoped_stop(&owner, active).await?;
            return Ok(StopResult::idle());
        }
        self.stop_locked().await
    }

    /// Called with lifecycle held, after comparing the logical owner for scoped Cancel.
    pub(in crate::engine) fn retire_scoped_stream(&self) {
        self.retire_current_stream(false);
    }

    /// Only shutdown's own retirement (not an accepted job or retained end)
    /// may mark the exact no-cause owner for omission from restart history.
    pub(in crate::engine) fn retire_current_stream(&self, shutdown: bool) {
        let had_session = {
            let mut inner = self.inner.lock();
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            if inner.session.is_some() {
                self.project(&mut inner, StreamState::Stopping, Step::Ending);
            }
            inner.session.is_some()
        };
        if had_session {
            self.audio_meter_stream_stopping();
        }
        {
            let mut inner = self.inner.lock();
            if shutdown {
                if let Some(owner) = inner
                    .attempt_owner
                    .as_ref()
                    .filter(|owner| owner.cause().is_none())
                {
                    if let Some(bus) = self.bus.get() {
                        bus.suppress_shutdown_end(owner.id.clone());
                    }
                }
            }
            inner.current_params = None;
            if let Some(session) = inner.session.take() {
                self.install_retirement(&mut inner, session, true);
            } else if inner.stop_owed() {
                // An identity owed an accepted Stop's end never ends without its
                // release proved.
                self.leave_to_stop(&mut inner);
            }
            if inner.retiring.is_some() {
                self.project(&mut inner, StreamState::Stopping, Step::Ending);
                self.end_current(&mut inner, None);
            } else {
                let state = self.project(&mut inner, StreamState::Idle, Step::Ending);
                let edge = Self::state_edge(&inner, state);
                self.end_current(&mut inner, Some(edge));
            }
        }
        self.known_good.lock().forget_candidate();
    }

    /// The `stop` body, with the caller ALREADY holding `lifecycle` (see
    /// [`Self::start_locked`] for why the split exists).
    /// Awaited straight through: never wrap it in a `timeout`, `select!` or abort.
    pub(crate) async fn stop_locked(&self) -> Result<StopResult, EngineError> {
        let (legacy, guarded) = {
            let inner = self.inner.lock();
            (
                inner
                    .legacy_stream
                    .as_ref()
                    .map(|legacy| legacy.id.clone())
                    .or_else(|| {
                        inner
                            .retiring
                            .as_ref()
                            .and_then(|slot| slot.retained_legacy_id().cloned())
                    }),
                inner
                    .session
                    .as_ref()
                    .is_some_and(|s| s.mic_release.is_some()),
            )
        };
        if let Some(target) = legacy {
            self.retire_scoped_stream();
            return self.settle_legacy_stop(target).await;
        }
        if guarded {
            self.retire_scoped_stream();
            let deadline = self.change_deadlines.lock().teardown();
            self.teardown_bounded(deadline).await.map_err(|_| {
                EngineError::Internal("verified microphone release unconfirmed".into())
            })?;
            return Ok(StopResult::idle());
        }
        {
            let mut inner = self.inner.lock();
            if inner.session.is_none() {
                self.end_current(&mut inner, None);
                return Ok(StopResult::idle());
            }
            self.project(&mut inner, StreamState::Stopping, Step::Ending);
        }
        // Take the session OUT from under the lock before tearing it down:
        // teardown blocks on thread joins and a GStreamer NULL transition
        // (hundreds of ms on an SBC, unbounded if an element hangs), so it runs on
        // a spawn_blocking thread (C4) — the async worker stays free to answer
        // other RPCs and the watchdog ping keeps acquiring `inner` meanwhile.
        let session = {
            let mut inner = self.inner.lock();
            inner.current_params = None;
            inner.session.take()
        };
        self.known_good.lock().forget_candidate();
        // ALSA enters Restoring before teardown and reacquires once teardown has run,
        // whether or not the pipeline reached NULL; PipeWire only clears concurrent
        // program-tail reporting. The coordinator owns that distinction on both calls.
        self.audio_meter_stream_stopping();
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        self.audio_meter_stream_released();
        // Drop the now-dead program preview leg and leave session mode: the teardown
        // has run, so re-arm the idle preview pipeline if a consumer is still
        // connected (Todo 58). The desired-active flag survives the transition. It
        // runs before the restore so no native work follows the final comparison.
        self.preview_leg.leave_session();
        let mut inner = self.restore_until_stable("after stop");
        let state = self.project(&mut inner, StreamState::Idle, Step::Ending);
        let edge = Self::state_edge(&inner, state);
        self.end_current(&mut inner, Some(edge));
        Ok(StopResult::idle())
    }

    /// Restore the saved audio backend without `inner` (the restore takes the
    /// monitor, registry and meter locks), then confirm it under `inner`; a preference saved meanwhile (a `next_only` reload) is
    /// restored too. The caller ends the stream under the returned guard, so a
    /// later save finds no identity.
    pub(super) fn restore_until_stable(&self, context: &str) -> parking_lot::MutexGuard<'_, Inner> {
        let progress = self.lifecycle.progress();
        let mut restored = self.cfg.lock().audio.backend;
        loop {
            if let Err(error) = self.apply_audio_backend(restored) {
                cerastream_core::jlog!(Error, "audio backend restore {context}: {error}");
            }
            progress();
            #[cfg(test)]
            self.restore_pass_for_test();
            let inner = self.inner.lock();
            let current = self.cfg.lock().audio.backend;
            if current == restored {
                return inner;
            }
            drop(inner);
            restored = current;
        }
    }
}
