//! The reaper: a slot's results finish its release, its identity's end, or its
//! quarantine; the tick, the runner's step 0 and a lifecycle holder's wait
//! all reap through it.

use super::*;

impl Engine {
    /// Expiry never takes lifecycle or waits for a native receipt.
    pub(super) fn expire_slot(&self, owner: &Arc<()>) {
        let mut inner = self.inner.lock();
        let matches = |slot: &SessionRetirement| Arc::ptr_eq(&slot.deadline_owner, owner);
        if !inner.retiring.as_ref().is_some_and(matches) {
            return;
        }
        self.expire_matched_slot(&mut inner);
    }

    pub(in crate::engine) fn expire_matched_slot(&self, inner: &mut Inner) {
        self.reap_session_retirement(inner);
        if let Some(slot) = inner.retiring.as_mut() {
            let current = slot.retained_id().is_none() && slot.idle_reload.is_none();
            slot.outlast("stop-publication");
            self.reap_session_retirement(inner);
            if current && inner.retiring.is_some() {
                self.quarantine_current(inner);
            }
        }
        self.runner.changed.notify_waiters();
    }

    /// The tick's reap: it never blocks on `inner`, and it leaves the reap and
    /// exit of a current identity the runner owes to the runner, in one hold.
    pub(in crate::engine) fn poll_session_retirement(&self) -> bool {
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        if inner.exit_owed().is_some() {
            return false;
        }
        self.reap_session_retirement(&mut inner)
    }

    pub(in crate::engine) fn reap_session_retirement(&self, inner: &mut Inner) -> bool {
        let reaped = self.reap_slot(inner);
        // Vacancy and the recorded end change here without a lifecycle edge.
        if !inner
            .retiring
            .as_ref()
            .is_some_and(|slot| slot.quiet_shutdown)
        {
            self.publish_authority(inner);
        }
        reaped
    }

    fn reap_slot(&self, inner: &mut Inner) -> bool {
        // An unwound publication resumes with its own token before anything else.
        self.publish_end(inner);
        let Some(retiring) = inner.retiring.as_mut() else {
            return true;
        };
        if !retiring.poll() {
            if retiring.failure.is_none() {
                return false;
            }
            let identity = retiring.identity();
            let stop_pending = retiring.stop_pending;
            let quiet_shutdown = std::mem::take(&mut retiring.quiet_shutdown);
            let dropped = match (&retiring.failure, retiring.idle_reload.as_mut()) {
                // Late is not failed: the apply itself still decides the request.
                (Some(RetirementFailure::Overdue { .. }), _) => false,
                (Some(failure), Some(reload)) => {
                    let (error, agreement) = match failure {
                        RetirementFailure::BackendApply { error, agreement } => {
                            (error.clone(), *agreement)
                        }
                        _ => (
                            EngineError::Internal("idle audio backend worker failed".into()),
                            None,
                        ),
                    };
                    reload.fail_request(error);
                    agreement == Some(self.cfg.lock().audio.backend)
                }
                _ => false,
            };
            // Quarantine is final for the identity: its slot keeps it until the
            // process ends or overdue work returns a verified release.
            if let Some(identity) = identity {
                let entering = inner.state != StreamState::Stopping;
                inner.write_state(StreamState::Stopping);
                let id = identity.0.id.clone();
                self.end_identity(
                    inner,
                    identity,
                    StopOutcome::Quarantined,
                    stop_pending,
                    Holder::KeptSlot,
                    |_, settlement| {
                        (entering || settlement.is_some() || quiet_shutdown).then(|| {
                            Event::status(StreamState::Stopping, false, None)
                                .with_attempt(settlement.as_ref().map(|_| id))
                                .with_stop_settlement(settlement)
                        })
                    },
                );
            }
            if dropped {
                inner.retiring = None;
                return true;
            }
            return false;
        }
        if retiring.failed() {
            // The recorded end stays quarantined; only the fence has gone.
            cerastream_core::jlog!(
                Warning,
                "overdue session retirement released everything it held; lifting the fence"
            );
            retiring.renew();
        }
        if retiring.handback_owed {
            self.run_handback(retiring, None);
            return false;
        }
        if let Some(IdleReload::Pending { backend, .. }) = &retiring.idle_reload {
            self.cfg.lock().audio.backend = *backend;
        }
        if retiring.restore_audio {
            let backend = self.cfg.lock().audio.backend;
            // A newer accepted choice keeps the slot until applied.
            if retiring.applied_backend != Some(backend) {
                retiring.apply_backend(self, backend, std::future::ready(()));
                return false;
            }
        }
        let identity = retiring.identity();
        let stop_pending = retiring.stop_pending;
        let reload = retiring.idle_reload.take();
        let ended = identity.is_some_and(|identity| {
            self.end_identity(
                inner,
                identity,
                StopOutcome::Released,
                stop_pending,
                Holder::ReleasedSlot,
                |inner, settlement| {
                    (inner.state == StreamState::Stopping || settlement.is_some()).then(|| {
                        Event::status(StreamState::Idle, false, None)
                            .with_stop_settlement(settlement)
                    })
                },
            )
        });
        if !ended {
            inner.retiring = None;
            if inner.state == StreamState::Stopping {
                // An identity-less release, or a late one whose end is already
                // quarantined, ends Stopping only when no accepted Stop still owns
                // the projection: reaping an intermediate graph never publishes
                // its identity's terminal Idle (model C1).
                let step = inner.holding_step();
                if self.project(inner, StreamState::Idle, step) == StreamState::Idle {
                    self.publish_lifecycle(inner, Self::state_edge(inner, StreamState::Idle));
                }
            }
        }
        if let Some(IdleReload::Pending { reply, .. }) = reload {
            // The reload's reply follows the vacancy its fence's end created.
            self.publish_authority(inner);
            #[cfg(test)]
            self.runner.seams.before_reload_reply(|| {
                self.bus
                    .get()
                    .and_then(|bus| bus.cached_snapshot())
                    .is_some_and(|snapshot| {
                        matches!(
                            snapshot.params,
                            Event::Status {
                                vacant: Some(true),
                                ..
                            }
                        )
                    })
            });
            let _caller = reply.send(Ok(()));
        }
        true
    }

    /// Advance until the slot is gone or failed, waking on slot task completion.
    /// The wait is registered before each advance, so a completion between the
    /// advance and the wait still wakes it.
    pub(in crate::engine) async fn await_session_retirement(&self) {
        loop {
            let changed = Arc::clone(&self.runner.changed).notified_owned();
            {
                let mut inner = self.inner.lock();
                if self.reap_session_retirement(&mut inner)
                    || inner
                        .retiring
                        .as_ref()
                        .is_some_and(|retirement| retirement.failure.is_some())
                {
                    return;
                }
            }
            #[cfg(test)]
            self.before_retirement_wait_for_test().await;
            changed.await;
        }
    }

    /// Reap only completed ownership; native teardown and preview rearm run on the
    /// retained task, never on this supervision thread. Busy locks skip this tick.
    /// A Stop's exit belongs to the runner (this thread has no runtime): a pass
    /// that lost lifecycle to this tick is re-kicked when the quiet guard drops.
    pub fn session_retirement_tick(&self) {
        // A pass parked after an unwind that changed nothing is retried here.
        self.runner.retry_parked();
        let Some(_lifecycle) = self.lifecycle.try_lock_quiet() else {
            return;
        };
        self.poll_session_retirement();
        #[cfg(test)]
        self.runner.seams.tick_holding();
    }

    #[cfg(test)]
    async fn before_retirement_wait_for_test(&self) {
        let barrier = self.runner.seams.before_wait.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("retirement wait observer");
            resume.await.expect("resume retirement wait");
        }
    }
}
