//! The `lifecycle-authority` surface: authority frames for the engine's own
//! lifecycle facts, and Stop targeted at one engine identity.

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, EventEnvelope, StopCause};
use cerastream_ipc::messages::{StopResult, StreamState, TargetedStopOutcome};
use cerastream_ipc::start_attempt::StartAttemptId;
use cerastream_ipc::EventBus;

use super::start_attempt::AttemptOwner;
use super::{Engine, Inner};

/// What a targeted Stop matched in its one critical section.
enum TargetedStop {
    Owner(Arc<AttemptOwner>),
    /// A legacy identity, current or retained; re-resolved after the lifecycle lock.
    Legacy,
}

impl Engine {
    /// Publish a lifecycle edge under the state lock that orders authority facts.
    pub(super) fn publish_lifecycle(&self, inner: &Inner, event: Event) {
        if let Some(bus) = self.bus.get() {
            let event = event.with_authority(&inner.authority());
            if inner.change_in_flight && inner.state == StreamState::Streaming {
                bus.publish_provisional_lifecycle(event);
            } else {
                bus.publish_lifecycle(event);
            }
        }
    }

    pub(super) fn sample_authority_snapshot(&self, bus: &EventBus) -> Option<EventEnvelope> {
        // Engine state precedes the bus lifecycle lock on both reads and publishes.
        let inner = self.inner.lock();
        let mut snapshot = bus.status_snapshot()?;
        if let Event::Status {
            state: StreamState::Streaming,
            stream_id: Some(id),
            active_encode,
            ..
        } = &mut snapshot.params
        {
            if inner.state == StreamState::Streaming
                && !inner.change_in_flight
                && inner.settled_encode_generation == inner.counter
                && inner.is_current_stream(id)
            {
                *active_encode = inner.session.as_ref().map(|s| Box::new(s.active_encode()));
            }
        }
        Some(snapshot)
    }

    /// Publish the authority facts if they changed without a lifecycle edge.
    pub(super) fn publish_authority(&self, inner: &Inner) {
        publish_authority(&self.bus, inner);
    }

    /// Run-loop backstop: publish any authority change no site published yet.
    pub fn authority_tick(&self) {
        let inner = self.inner.lock();
        self.publish_authority(&inner);
    }

    /// Stop only the named identity. The match and its effects share one `inner`
    /// section, so a Stop for any other stream changes nothing.
    pub(super) async fn stop_targeted(
        &self,
        target: StartAttemptId,
        cause: StopCause,
    ) -> Result<StopResult, EngineError> {
        let reply = |state, outcome| StopResult {
            state,
            attempt_id: Some(target.clone()),
            outcome: Some(outcome),
        };
        let matched = {
            let mut inner = self.inner.lock();
            inner.reservations.prune_now();
            if inner.reservations.remove(&target) {
                return Ok(reply(inner.state, TargetedStopOutcome::NotStarted));
            }
            let retained = inner
                .retiring
                .as_ref()
                .and_then(|retiring| retiring.attempt_owner())
                .filter(|owner| owner.id == target)
                .cloned();
            if let Some(owner) = inner
                .attempt_owner
                .clone()
                .filter(|owner| owner.id == target)
                .or(retained)
            {
                if owner.stop_requested.swap(true, Ordering::AcqRel) {
                    return Ok(reply(inner.state, owner.stop_outcome()));
                }
                owner.record_cause(cause);
                if inner
                    .attempt_owner
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &owner))
                {
                    owner.cancel_initial();
                    inner.intent.clear_transaction();
                    inner.intent.projection_diverged = false;
                    if let Some(cancel) = &inner.transition_cancel {
                        cancel.store(true, Ordering::SeqCst);
                    }
                }
                self.publish_authority(&inner);
                TargetedStop::Owner(owner)
            } else if let Some(legacy) = inner
                .legacy_stream
                .as_mut()
                .filter(|legacy| legacy.id == target)
            {
                if std::mem::replace(&mut legacy.stop_requested, true) {
                    return Ok(reply(inner.state, TargetedStopOutcome::Retiring));
                }
                legacy.record_cause(cause);
                inner.intent.clear_transaction();
                inner.intent.projection_diverged = false;
                if let Some(cancel) = &inner.transition_cancel {
                    cancel.store(true, Ordering::SeqCst);
                }
                self.publish_authority(&inner);
                TargetedStop::Legacy
            } else if let Some(legacy) = inner
                .retiring
                .as_mut()
                .and_then(super::retirement::SessionRetirement::retained_legacy)
                .filter(|legacy| legacy.id == target)
            {
                let duplicate = std::mem::replace(&mut legacy.stop_requested, true);
                if duplicate {
                    return Ok(reply(inner.state, legacy_outcome(&inner, &target)));
                }
                legacy.record_cause(cause);
                self.publish_authority(&inner);
                TargetedStop::Legacy
            } else {
                return Ok(reply(inner.state, TargetedStopOutcome::NotTarget));
            }
        };

        let _lifecycle = self.lifecycle.lock().await;
        let outcome = match matched {
            TargetedStop::Owner(owner) => {
                let (current, retained) = {
                    let inner = self.inner.lock();
                    let same = |other: Option<&Arc<AttemptOwner>>| {
                        other.is_some_and(|other| Arc::ptr_eq(other, &owner))
                    };
                    (
                        same(inner.attempt_owner.as_ref()),
                        same(inner.retiring.as_ref().and_then(|r| r.attempt_owner())),
                    )
                };
                if current {
                    self.retire_scoped_stream();
                }
                if current || retained {
                    match self.settle_scoped_stop(&owner, current).await {
                        Ok(()) => TargetedStopOutcome::Released,
                        Err(EngineError::StopRetiring(_)) => TargetedStopOutcome::Retiring,
                        Err(error) => match owner.stop_outcome() {
                            TargetedStopOutcome::Quarantined => TargetedStopOutcome::Quarantined,
                            _ => return Err(error),
                        },
                    }
                } else {
                    // It ended while this Stop waited for the lifecycle lock.
                    owner.stop_outcome()
                }
            }
            TargetedStop::Legacy => {
                // Re-resolve under `inner`: the identity may have moved to a slot,
                // or ended, while this Stop waited for the lifecycle lock.
                let (current, retained) = {
                    let inner = self.inner.lock();
                    (
                        inner
                            .legacy_stream
                            .as_ref()
                            .is_some_and(|legacy| legacy.id == target),
                        inner
                            .retiring
                            .as_ref()
                            .is_some_and(|slot| slot.retained_legacy_id() == Some(&target)),
                    )
                };
                if current {
                    self.stop_locked().await?;
                } else if retained {
                    // No slot is installed without the lifecycle lock this Stop
                    // holds, so the bounded wait settles only the matched slot.
                    let deadline = self.change_deadlines.lock().teardown();
                    let _settled = self.teardown_bounded(deadline).await;
                }
                legacy_outcome(&self.inner.lock(), &target)
            }
        };
        let state = self.inner.lock().state;
        Ok(reply(state, outcome))
    }
}

/// A legacy identity's Stop outcome: live or retiring, quarantined, or ended.
fn legacy_outcome(inner: &Inner, target: &StartAttemptId) -> TargetedStopOutcome {
    if inner
        .legacy_stream
        .as_ref()
        .is_some_and(|legacy| legacy.id == *target)
    {
        return TargetedStopOutcome::Retiring;
    }
    match inner.retiring.as_ref() {
        Some(retiring) if retiring.retained_legacy_id() == Some(target) => {
            if retiring.failed() {
                TargetedStopOutcome::Quarantined
            } else {
                TargetedStopOutcome::Retiring
            }
        }
        _ => TargetedStopOutcome::Released,
    }
}

/// Publish `inner`'s authority facts on `bus` if they changed. Callers hold `inner`.
pub(crate) fn publish_authority(bus: &OnceLock<EventBus>, inner: &Inner) {
    if let Some(bus) = bus.get() {
        bus.publish_authority(inner.authority());
    }
}
