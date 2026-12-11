//! The end claim and its publication: one end per identity, claimed under
//! `inner` and published once, resumed by its own token after an unwind.

use super::*;

impl Engine {
    /// Claim and publish an identity's end. `edge` builds the lifecycle edge from
    /// the receipt the claim owes and changes nothing; `None` commits an
    /// authority-only frame. A released slot's edge is its Idle, adopted with the
    /// commit. Returns false if the end was already claimed with another outcome
    /// or published.
    pub(in crate::engine) fn end_identity(
        &self,
        inner: &mut Inner,
        (record, live_ms): (Arc<StopRecord>, u64),
        outcome: StopOutcome,
        stop_pending: bool,
        holder: Holder,
        edge: impl FnOnce(&Inner, Option<StopSettlement>) -> Option<Event>,
    ) -> bool {
        let resumed = inner
            .stop_ledger
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.record, &record));
        if !resumed {
            // Another identity's unwound end finishes first: one pending end at a time.
            self.publish_end(inner);
            let Some(claim) = inner
                .stop_ledger
                .prepare_claim(&record, outcome, stop_pending)
            else {
                if holder == Holder::Current {
                    inner.take_current_identity();
                }
                return false;
            };
            let settlement = claim.receipt.then(|| StopSettlement {
                attempt_id: record.id.clone(),
                outcome,
            });
            let edge = edge(inner, settlement);
            #[cfg(test)]
            self.runner.seams.before_claim();
            // Nothing fallible from here: the claim is observable only with its owner.
            inner.stop_ledger.commit_claim(&record, &claim);
            match holder {
                Holder::Current => inner.take_current_identity(),
                // The release is claimed: the slot adopts the derived state when
                // it is Idle, which never publishes, so this region stays off the
                // Bus. Were another identity's accepted Stop to own the projection
                // (unreachable: a retained slot fences every other identity), the
                // state would be left as it is, while the slot's Idle edge below
                // is still stored and published.
                Holder::ReleasedSlot
                    if edge.is_some()
                        && inner.projection(StreamState::Idle, Step::Ending)
                            == StreamState::Idle =>
                {
                    self.project(inner, StreamState::Idle, Step::Ending);
                }
                Holder::ReleasedSlot | Holder::KeptSlot | Holder::KeptCurrent => {}
            }
            inner.last_end = Some(StreamEnd {
                stream_id: record.id.clone(),
                outcome,
                cause: claim.cause,
                live_ms,
            });
            inner.stop_ledger.pending = Some(PendingEnd {
                record,
                claim,
                edge,
                release_slot: holder == Holder::ReleasedSlot,
            });
        }
        self.publish_end(inner);
        true
    }

    /// Publish the pending end: the post-release authority view on one Bus
    /// commit per token, then the slot may go, then the ledger, then the record.
    pub(in crate::engine) fn publish_end(&self, inner: &mut Inner) {
        let Some(pending) = inner.stop_ledger.pending.clone() else {
            return;
        };
        if let Some(bus) = self.bus.get() {
            let view = inner.authority_after(pending.release_slot);
            let edge = pending.edge.map(|edge| edge.with_authority(&view));
            bus.commit_end(pending.claim.token, edge, view, inner.live_proof());
        }
        #[cfg(test)]
        self.after_end_commit_for_test();
        if pending.release_slot {
            inner.retiring = None;
            self.runner.changed.notify_waiters();
        }
        inner
            .stop_ledger
            .mark_published(&pending.record, pending.claim.token);
        pending.record.deadline.lock().take();
        inner.stop_ledger.pending = None;
        pending.record.changed.notify_waiters();
    }

    /// Terminal exit for the current identity. A retirement slot takes custody of
    /// it and the caller's `edge` is published as before; with no slot, the end is
    /// claimed now and `edge` is the frame that publishes it.
    pub(in crate::engine) fn end_current(&self, inner: &mut Inner, edge: Option<Event>) {
        let quarantined = inner.quarantined();
        if quarantined && inner.retiring.is_none() {
            return;
        }
        if let Some(slot) = inner.retiring.as_mut() {
            if quarantined {
                slot.keep_quarantined();
            }
            if let Some(owner) = inner.attempt_owner.take() {
                slot.track_attempt(owner);
            }
            if let Some(legacy) = inner.legacy_stream.take() {
                slot.track_legacy(legacy);
            }
        } else {
            // Another identity's unwound end finishes before this one leaves `inner`.
            self.publish_end(inner);
            if inner.session.is_none() && inner.stop_owed() {
                // An identity owed an accepted Stop's end never ends without its
                // release proved, whatever its caller decided before that Stop
                // was accepted: it moves into the slot that proves it.
                self.leave_to_stop(inner);
                return;
            }
            if let Some(identity) = inner.current_identity() {
                let state = inner.state;
                self.end_identity(
                    inner,
                    identity,
                    StopOutcome::Released,
                    false,
                    Holder::Current,
                    |inner, settlement| match edge {
                        Some(edge) => Some(edge.with_stop_settlement(settlement)),
                        None => settlement.map(|settlement| {
                            Self::state_edge(inner, state).with_stop_settlement(Some(settlement))
                        }),
                    },
                );
                return;
            }
        }
        match edge {
            Some(edge) => self.publish_lifecycle(inner, edge),
            None => self.publish_authority(inner),
        }
    }
}
