//! The lifecycle projection the Bus numbers its lifecycle frames against, and the
//! settled cut a subscriber is given without waiting for the engine.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::{topic_index, Cut, EventAudience, EventBus, ProofToken};
use crate::events::{AuthorityView, Event, EventEnvelope, StopSettlement};
use crate::messages::{EventTopic, StreamState};
use crate::start_attempt::StartAttemptId;

#[derive(Debug)]
pub(super) struct Lifecycle {
    pub(super) state: StreamState,
    pub(super) attempt: Option<StartAttemptId>,
    stop_settlement: Option<StopSettlement>,
    authority: AuthorityView,
    /// The engine's proof published with this projection: none on a provisional
    /// frame, nor whenever the engine has no settled live owner.
    proof: Option<ProofToken>,
    /// The token of the last stream end committed through [`EventBus::commit_end`].
    end_token: Option<u64>,
}

impl EventBus {
    /// Seed the lifecycle projection before the engine starts serving IPC.
    pub fn initialize_lifecycle(&self) {
        let mut lifecycle = self.lifecycle();
        let current = lifecycle.insert(Lifecycle {
            state: StreamState::Idle,
            attempt: None,
            stop_settlement: None,
            authority: AuthorityView::default(),
            proof: None,
            end_token: None,
        });
        self.cache(current);
    }

    fn persist_authority(&self, before: Option<&Lifecycle>, after: &AuthorityView) {
        if let Some(history) = self.history().as_ref() {
            let vacant = AuthorityView::default();
            history.publish(before.map_or(&vacant, |current| &current.authority), after);
        }
    }

    /// Publish a lifecycle edge with the engine's proof for the projection it
    /// creates. The engine calls this under its state lock.
    pub fn publish_lifecycle(&self, event: Event, proof: Option<ProofToken>) -> u64 {
        self.lifecycle_edge(&mut self.lifecycle(), event, proof, false, None)
    }

    /// A rebuild can reach Streaming before its outcome gate passes. Keep its
    /// telemetry on the ordinary ring, but do not offer it as authority evidence:
    /// its cut carries no proof.
    pub fn publish_provisional_lifecycle(&self, event: Event) -> u64 {
        self.lifecycle_edge(&mut self.lifecycle(), event, None, true, None)
    }

    /// Commit a stream end once per `token`: its lifecycle edge, or an authority
    /// frame when it has none, with the engine's proof for the post-release cut.
    /// A repeat after an unwind sends nothing.
    pub fn commit_end(
        &self,
        token: u64,
        edge: Option<Event>,
        view: AuthorityView,
        proof: Option<ProofToken>,
    ) -> Option<u64> {
        let mut lifecycle = self.lifecycle();
        if lifecycle.as_ref().and_then(|current| current.end_token) == Some(token) {
            return None;
        }
        match edge {
            Some(event) => {
                Some(self.lifecycle_edge(&mut lifecycle, event, proof, false, Some(token)))
            }
            None => self.authority_frame(&mut lifecycle, view, proof, Some(token)),
        }
    }

    /// Number the edge and record the projection it creates before fanning it out.
    fn lifecycle_edge(
        &self,
        lifecycle: &mut Option<Lifecycle>,
        event: Event,
        proof: Option<ProofToken>,
        provisional: bool,
        end_token: Option<u64>,
    ) -> u64 {
        if let Event::Status {
            state,
            attempt_id,
            stop_settlement,
            stream_id,
            vacant,
            capture_transition_active,
            stop_cause,
            last_end,
            ..
        } = &event
        {
            let authority = match vacant {
                Some(vacant) => AuthorityView {
                    stream_id: stream_id.clone(),
                    vacant: *vacant,
                    capture_transition_active: capture_transition_active.unwrap_or_default(),
                    stop_cause: *stop_cause,
                    last_end: last_end.clone(),
                },
                None => lifecycle
                    .as_ref()
                    .map(|current| current.authority.clone())
                    .unwrap_or_default(),
            };
            let next = Lifecycle {
                state: *state,
                attempt: attempt_id.clone(),
                stop_settlement: stop_settlement.clone(),
                authority,
                proof,
                end_token: end_token.or(lifecycle.as_ref().and_then(|current| current.end_token)),
            };
            let stamped = self.stamp(event, EventAudience::Everyone, true, provisional);
            self.persist_authority(lifecycle.as_ref(), &next.authority);
            self.cache(lifecycle.insert(next));
            return self.fanout(stamped);
        }
        self.send(event, EventAudience::Everyone, true, provisional)
    }

    /// Publish the engine's authority facts when they changed without a lifecycle
    /// edge. The engine calls this under its state lock; an unchanged view sends
    /// nothing. Only authority subscribers receive the frame.
    pub fn publish_authority(&self, view: AuthorityView, proof: Option<ProofToken>) -> Option<u64> {
        self.authority_frame(&mut self.lifecycle(), view, proof, None)
    }

    fn authority_frame(
        &self,
        lifecycle: &mut Option<Lifecycle>,
        view: AuthorityView,
        proof: Option<ProofToken>,
        end_token: Option<u64>,
    ) -> Option<u64> {
        let current = lifecycle.as_mut()?;
        if let Some(token) = end_token {
            current.end_token = Some(token);
        }
        if current.authority == view {
            // No frame. A changed proof alone (a claim or a settle that left the
            // view as it was) still reaches the cut; an unchanged one rebuilds
            // nothing, so the engine's 200 ms tick costs no allocation.
            if !same_proof(current.proof.as_ref(), proof.as_ref()) {
                current.proof = proof;
                self.cache(current);
            }
            return None;
        }
        let event = Event::status(current.state, current.state == StreamState::Streaming, None)
            .with_attempt(current.attempt.clone())
            .with_authority(&view);
        let stamped = self.stamp(event, EventAudience::Authority, true, false);
        self.persist_authority(Some(current), &view);
        current.authority = view;
        current.proof = proof;
        self.cache(current);
        Some(self.fanout(stamped))
    }

    /// The last settled cut, read without the lifecycle lock or the engine.
    #[must_use]
    pub fn cached_snapshot(&self) -> Option<EventEnvelope> {
        self.cut().map(|cut| cut.0.clone())
    }

    /// The last settled cut and the engine's proof published with it, read
    /// without the lifecycle lock or the engine.
    #[must_use]
    pub fn authority_cut(&self) -> Option<(EventEnvelope, Option<ProofToken>)> {
        self.cut().map(|cut| (*cut).clone())
    }

    fn cut(&self) -> Option<Arc<Cut>> {
        let cut = self
            .inner
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        #[cfg(test)]
        super::tests::at(super::tests::Point::CutTaken, self);
        cut
    }

    /// Rebuild the cache inside the section that numbered its last frame, before
    /// that frame fans out. [`Self::snapshot`] then reads the NEXT watermarks, so the
    /// cut never re-admits the frame it represents.
    fn cache(&self, current: &Lifecycle) {
        let cut = Arc::new((self.snapshot(current), current.proof.clone()));
        let previous = self
            .inner
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(cut);
        #[cfg(test)]
        super::tests::at(super::tests::Point::CutReplaced, self);
        drop(previous);
    }

    pub(super) fn snapshot(&self, current: &Lifecycle) -> EventEnvelope {
        let mut snapshot =
            Event::status(current.state, current.state == StreamState::Streaming, None)
                .with_attempt(current.attempt.clone())
                .with_stop_settlement(current.stop_settlement.clone())
                .with_authority(&current.authority)
                .as_snapshot();
        let seq = &self.inner.seqs[topic_index(EventTopic::Status)];
        // The opted-in view reserves zero without changing legacy numbering.
        snapshot.set_seq(seq.load(Ordering::Relaxed));
        let mut envelope = EventEnvelope::new(snapshot);
        envelope.lifecycle = true;
        envelope.take_authority_capture_transition();
        envelope.authority_seq = self.inner.authority_seq.load(Ordering::Relaxed);
        envelope
    }
}

fn same_proof(a: Option<&ProofToken>, b: Option<&ProofToken>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::super::tests::{hook, unhook, Point};
    use super::*;

    fn status(streaming: bool) -> Event {
        let state = if streaming {
            StreamState::Streaming
        } else {
            StreamState::Idle
        };
        Event::status(state, streaming, None)
    }

    fn live_view(stream: &str) -> AuthorityView {
        AuthorityView {
            stream_id: Some(StartAttemptId::try_from(stream.to_owned()).expect("a UUIDv4")),
            vacant: false,
            ..AuthorityView::default()
        }
    }

    const STREAM: &str = "0b7c9f2e-1d34-4a8b-9c21-5e6f7a8b9c0d";

    /// The current lifecycle as a fresh snapshot, built under the lifecycle lock.
    fn fresh(bus: &EventBus) -> Option<EventEnvelope> {
        let lifecycle = bus.lifecycle();
        lifecycle.as_ref().map(|current| bus.snapshot(current))
    }

    /// Publish once, with a subscriber joining the authority ring as the frame
    /// finishes fanning out: the cut it reads there is all it learns of that frame.
    fn join_at_fanout(publish: impl FnOnce(&EventBus)) -> (EventBus, Option<EventEnvelope>) {
        let bus = EventBus::new();
        bus.initialize_lifecycle();
        let joined = Rc::new(RefCell::new(None));
        let record = Rc::clone(&joined);
        hook(move |point, bus| {
            if point == Point::FannedOut {
                let receiver = bus.inner.authority.subscribe();
                *record.borrow_mut() = Some((bus.cached_snapshot(), receiver));
            }
        });
        publish(&bus);
        unhook();
        let (cut, receiver) = joined.take().expect("the frame fanned out");
        assert!(
            receiver.is_empty(),
            "fixture: the frame went out before this subscriber joined"
        );
        (bus, cut)
    }

    /// A subscriber that joins as a frame fans out finds that frame in its cut:
    /// the cut is rebuilt in the numbering section, before the fanout.
    #[test]
    fn a_subscriber_joining_as_a_frame_fans_out_finds_it_in_the_cut() {
        let (bus, cut) = join_at_fanout(|bus| {
            bus.publish_lifecycle(status(true).with_authority(&live_view(STREAM)), None);
        });
        assert_eq!(
            cut,
            fresh(&bus),
            "a subscriber joining as a lifecycle edge fans out must find that edge in its cut"
        );
        let (bus, cut) = join_at_fanout(|bus| {
            bus.publish_authority(live_view(STREAM), None);
        });
        assert_eq!(
            cut,
            fresh(&bus),
            "a subscriber joining as an authority frame fans out must find that frame in its cut"
        );
    }

    /// Architecture guard, not a delivery proof: the cache lock covers only an `Arc`
    /// swap or clone. A reader's `try_lock` finds it free while a reader copies the
    /// cut and while a writer drops the one it replaced.
    #[test]
    fn the_cache_lock_is_free_while_a_cut_is_copied_or_dropped() {
        let bus = EventBus::new();
        bus.initialize_lifecycle();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&seen);
        hook(move |point, bus| {
            if matches!(point, Point::CutTaken | Point::CutReplaced) {
                record
                    .borrow_mut()
                    .push((point, bus.inner.cached.try_lock().is_ok()));
            }
        });
        let _ = bus.cached_snapshot();
        bus.publish_lifecycle(status(true), None);
        unhook();
        assert_eq!(
            *seen.borrow(),
            [(Point::CutTaken, true), (Point::CutReplaced, true)],
            "the cache lock must be free while a cut is copied or dropped"
        );
    }

    fn cut_proof(bus: &EventBus) -> Option<ProofToken> {
        bus.authority_cut().expect("a cut").1
    }

    /// W1, structural (the Bus side; the engine's tick has its own test): the
    /// engine republishes its proof every 200 ms. Unchanged inputs send nothing
    /// and keep the same cut `Arc`; a proof-only change reaches the cut without a
    /// frame; a provisional edge clears it; a genuine view change still publishes.
    #[test]
    fn a_proof_only_change_reaches_the_cut_quietly_and_an_unchanged_one_rebuilds_nothing() {
        let bus = EventBus::new();
        bus.initialize_lifecycle();
        let mut ring = bus.inner.authority.subscribe();
        let (first, second): (ProofToken, ProofToken) = (Arc::new(1_u8), Arc::new(2_u8));
        let held = || bus.inner.cached.lock().unwrap().clone().expect("a cut");
        assert!(
            bus.publish_authority(live_view(STREAM), Some(Arc::clone(&first)))
                .is_some(),
            "fixture: a new view publishes"
        );
        ring.try_recv().expect("fixture: the view's frame");
        let cut = held();

        assert_eq!(
            bus.publish_authority(live_view(STREAM), Some(Arc::clone(&first))),
            None,
            "unchanged inputs send nothing"
        );
        assert!(
            Arc::ptr_eq(&cut, &held()),
            "unchanged inputs rebuild nothing"
        );

        assert_eq!(
            bus.publish_authority(live_view(STREAM), Some(Arc::clone(&second))),
            None,
            "a proof-only change sends no frame"
        );
        assert!(
            ring.try_recv().is_err(),
            "a proof-only change fans nothing out"
        );
        assert!(
            cut_proof(&bus).is_some_and(|proof| Arc::ptr_eq(&proof, &second)),
            "a proof-only change reaches the cut"
        );
        assert_eq!(cut.0, held().0, "with the same view and watermarks");

        bus.publish_provisional_lifecycle(status(true).with_authority(&live_view(STREAM)));
        assert!(
            cut_proof(&bus).is_none(),
            "a provisional edge carries no proof"
        );
        assert!(
            bus.publish_authority(AuthorityView::default(), None)
                .is_some(),
            "a genuine authority change is never suppressed"
        );
    }
}
