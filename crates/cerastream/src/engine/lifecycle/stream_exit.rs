//! Stream exits: the untargeted Stop, current-stream retirement, and the
//! legacy `stop` body.

use super::*;
use crate::engine::retirement::ReleaseAudio;

pub(in crate::engine) enum RetireFor {
    LegacyStop,
    TargetedStop,
    ChangeFailed,
    Shutdown,
}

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
            // A Start waiting for discovery has no stream identity to stop yet.
            self.stop_listing_wait.notify_waiters();
            let target = inner.current_stream().map(|(id, _)| id);
            inner.record_untargeted_stop();
            if let Some(record) = inner.current_record() {
                self.arm_stop_deadline(record);
            }
            self.publish_authority(&inner);
            target
        };
        // Serialize against an in-flight start() for the rest of this call so we never
        // no-op on the transient Starting/session:None state and orphan the late
        // start's session (C2). Held until stop returns. A config change holds the
        // SAME mutex until it returns, except that a live camera swap releases it
        // once its splice is staged (`camera_swap.rs`). An ordinary Stop can time
        // out waiting for that permit; this does not bound matching or publication.
        let _lifecycle =
            tokio::time::timeout_at(self.stop_publication_deadline(), self.lifecycle.lock())
                .await
                .map_err(|_| {
                    EngineError::Internal("Stop could not obtain lifecycle custody".into())
                })?;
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
                self.retire_current_stream(RetireFor::LegacyStop);
            }
            self.settle_scoped_stop(&owner, active).await?;
            return Ok(StopResult::idle());
        }
        self.stop_locked().await
    }

    /// Once retirement or quarantine has won the engine lock, settle the Apply
    /// before publishing the exit. Recording the legacy cause alone does not win.
    pub(in crate::engine) fn settle_legacy_stop_change(&self, inner: &mut Inner) {
        if let Some(record) = inner.current_record().cloned() {
            if inner.stop_ledger.change.legacy_stop_retiring(&record.id) {
                self.announce_owed_locked(inner);
            }
        }
    }

    /// Retire the current owner. Only shutdown may omit a no-cause owner from
    /// restart history; only a legacy Stop can still owe an Apply verdict here.
    pub(in crate::engine) fn retire_current_stream(&self, reason: RetireFor) {
        {
            let mut inner = self.inner.lock();
            let shutdown = match reason {
                RetireFor::LegacyStop => {
                    self.settle_legacy_stop_change(&mut inner);
                    false
                }
                RetireFor::TargetedStop | RetireFor::ChangeFailed => false,
                RetireFor::Shutdown => true,
            };
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            let quiet_shutdown = shutdown
                && inner.attempt_owner.is_none()
                && inner
                    .current_record()
                    .is_none_or(|record| record.cause().is_none())
                && inner.session.is_some();
            if inner.session.is_some() {
                if quiet_shutdown {
                    // Revoke the live proof before teardown, without announcing an
                    // ordinary service shutdown as a user-initiated Stop.
                    inner.write_state(StreamState::Stopping);
                } else {
                    self.project(&mut inner, StreamState::Stopping, Step::Ending);
                }
            }
            if shutdown {
                if let Some(record) = inner
                    .current_record()
                    .filter(|record| record.cause().is_none())
                {
                    if let Some(bus) = self.bus.get() {
                        bus.suppress_shutdown_end(record.id.clone());
                    }
                }
            }
            inner.current_params = None;
            if let Some(session) = inner.session.take() {
                let audio = if quiet_shutdown {
                    ReleaseAudio::QuietShutdown
                } else {
                    ReleaseAudio::RestoreBackend
                };
                self.install_retirement(&mut inner, session, audio);
                if quiet_shutdown {
                    let legacy = inner.legacy_stream.take();
                    if let Some(slot) = &mut inner.retiring {
                        slot.quiet_shutdown = true;
                        if let Some(legacy) = legacy {
                            slot.track_legacy(legacy);
                        }
                    }
                }
            } else if inner.exit_owed().is_some() {
                // An identity whose exit is owed never leaves without its release
                // proved.
                self.leave_to_stop(&mut inner);
            }
            if !quiet_shutdown {
                if inner.retiring.is_some() {
                    self.project(&mut inner, StreamState::Stopping, Step::Ending);
                    self.end_current(&mut inner, None);
                } else {
                    let state = self.project(&mut inner, StreamState::Idle, Step::Ending);
                    let edge = Self::state_edge(&inner, state);
                    self.end_current(&mut inner, Some(edge));
                }
            }
        }
        self.known_good.lock().forget_candidate();
    }

    /// The `stop` body, with the caller ALREADY holding `lifecycle` (see
    /// [`Self::start_locked`] for why the split exists).
    /// Awaited straight through: never wrap it in a `timeout`, `select!` or abort.
    pub(crate) async fn stop_locked(&self) -> Result<StopResult, EngineError> {
        let legacy = {
            let mut inner = self.inner.lock();
            if inner.quarantined() {
                return Err(EngineError::Internal("session release unconfirmed".into()));
            }
            if inner.session.is_none()
                && inner
                    .retiring
                    .as_ref()
                    .is_none_or(|slot| slot.has_idle_reload())
            {
                self.end_current(&mut inner, None);
                return Ok(StopResult::idle());
            }
            inner
                .legacy_stream
                .as_ref()
                .map(|legacy| legacy.id.clone())
                .or_else(|| {
                    inner
                        .retiring
                        .as_ref()
                        .and_then(|slot| slot.retained_legacy_id().cloned())
                })
        };
        self.retire_current_stream(RetireFor::LegacyStop);
        if let Some(target) = legacy {
            return self.settle_legacy_stop(target).await;
        }
        let deadline = self.change_deadlines.lock().teardown();
        self.teardown_bounded(deadline)
            .await
            .map_err(|_| EngineError::Internal("session release unconfirmed".into()))?;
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
