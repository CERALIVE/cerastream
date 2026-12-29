//! The `lifecycle-authority` surface: authority frames for the engine's own
//! lifecycle facts, and Stop targeted at one engine identity.

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, EventEnvelope, StopCause, StopOutcome};
use cerastream_ipc::messages::{StopParams, StopResult, StreamState, TargetedStopOutcome};
use cerastream_ipc::start_attempt::StartAttemptId;
use cerastream_ipc::EventBus;
use tokio::time::Instant;

use super::lifecycle::LiveProof;
use super::start_attempt::AttemptOwner;
use super::stop_ledger::{Found, StopRecord};
use super::{Engine, Inner};

/// Where a targeted Stop found the identity it names.
enum Held {
    Owner(Arc<AttemptOwner>),
    Legacy,
    Retained,
}

/// The kind of in-flight path a matched Stop may cut into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CutIn {
    /// A fresh Start's launch.
    Launch,
    /// An Apply and its rebuild.
    Apply,
    /// A live layout write.
    Layout,
    /// Capture rebind and recovery, audio-mix rebind, meter, a session's media.
    Camera,
}

impl Engine {
    pub(super) fn claim_graph_admission(
        &self,
        path: CutIn,
    ) -> Result<Arc<cerastream_transport::ReconnectCancel>, EngineError> {
        let mut inner = self.inner.lock();
        if inner.stop_cuts_in(path) {
            return Err(EngineError::StartCancelled);
        }
        let token = Arc::new(cerastream_transport::ReconnectCancel::default());
        inner.rebuild_cancel = Some((Arc::clone(&token), path));
        Ok(token)
    }

    pub(crate) async fn stop_impl(
        &self,
        params: Option<StopParams>,
    ) -> Result<StopResult, EngineError> {
        let Some(params) = params else {
            return self.stop_untargeted().await;
        };
        if let Some(target) = params.attempt_id {
            self.stop_targeted(
                target,
                params.cause.unwrap_or(StopCause::Client),
                params.discard_change,
            )
            .await
        } else if params.discard_change.is_some() {
            Err(EngineError::ParamsInvalid(
                "discard_change requires a targeted stop".into(),
            ))
        } else {
            self.stop_untargeted().await
        }
    }

    /// Publish a lifecycle edge under the state lock that orders authority facts,
    /// with the proof for the projection it creates.
    pub(super) fn publish_lifecycle(&self, inner: &Inner, event: Event) {
        if let Some(bus) = self.bus.get() {
            let event = event.with_authority(&inner.authority());
            if inner.change_in_flight && inner.state == StreamState::Streaming {
                bus.publish_provisional_lifecycle(event);
            } else {
                bus.publish_lifecycle(event, inner.live_proof());
            }
        }
    }

    /// The authority snapshot an IPC worker serves on subscribe and resync (W3).
    /// It never takes `inner`: it reads the Bus's cut and samples the encode
    /// through the proof published with it, checking the epoch before and after,
    /// so a transition or claim that lands in between discards the sample.
    pub(super) fn read_authority_snapshot(&self, bus: &EventBus) -> Option<EventEnvelope> {
        #[cfg(test)]
        self.runner.seams.authority_read();
        let (mut snapshot, proof) = bus.authority_cut()?;
        let proof = proof.and_then(|proof| proof.downcast::<LiveProof>().ok());
        if let (Some(proof), Event::Status { active_encode, .. }) = (proof, &mut snapshot.params) {
            if proof.current() {
                #[cfg(test)]
                self.runner.seams.after_epoch_check();
                let sample = proof.sample();
                if proof.current() {
                    *active_encode = sample.map(Box::new);
                }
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

    /// Stop only the named identity. The match, its ledger transition and its
    /// first-match effects share one `inner` section, so a Stop for any other
    /// stream changes nothing. The runner then retires it; this reply waits for
    /// nothing but the identity's published end, until its deadline.
    pub(super) async fn stop_targeted(
        &self,
        target: StartAttemptId,
        cause: StopCause,
        discard: Option<cerastream_ipc::config_change::ChangeAttemptId>,
    ) -> Result<StopResult, EngineError> {
        #[cfg(test)]
        {
            let barrier = self.stop_match_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                let _ = entered.send(());
                let _ = resume.await;
            }
        }
        let preview = self.preview_leg.capture_geometry();
        let discard = discard.map(String::from);
        let mut undo = false;
        #[cfg(test)]
        self.runner.seams.before_accept().await;
        let (found, state, deadline) = {
            let mut inner = self.inner.lock();
            // The reply's budget runs from acceptance, not from the wait for `inner`.
            let deadline = Instant::now() + self.change_deadlines.lock().teardown();
            #[cfg(test)]
            {
                *self.runner.seams.stop_deadline.lock() = Some(deadline);
            }
            if let Some(id) = discard.as_deref() {
                undo = preview.discard(&target, id);
            }
            inner.reservations.prune_now();
            let found = if inner.reservations.remove(&target) {
                Err(TargetedStopOutcome::NotStarted)
            } else {
                self.accept_targeted(&mut inner, &target, cause)
                    .ok_or(TargetedStopOutcome::NotTarget)
            };
            (found, inner.state, deadline)
        };
        if matches!(found, Ok(Found::Held { .. } | Found::Ending(_))) {
            self.runner.kick();
        }
        if undo {
            let director = Arc::clone(&self.preview_leg);
            let persist = tokio::task::spawn_blocking(move || {
                preview.persist();
                director.refresh_idle();
            });
            if let Ok(joined) = tokio::time::timeout_at(deadline, persist).await {
                joined
                    .map_err(|err| EngineError::Internal(format!("preview undo worker: {err}")))?;
            }
        }
        let outcome = match found {
            Err(outcome) => outcome,
            Ok(Found::Ended(StopOutcome::Released)) => TargetedStopOutcome::NotTarget,
            Ok(Found::Ended(StopOutcome::Quarantined)) => TargetedStopOutcome::Quarantined,
            Ok(Found::Held {
                record,
                first: false,
            }) => record.sample(),
            Ok(
                Found::Held {
                    record,
                    first: true,
                }
                | Found::Ending(record),
            ) => published_by(&record, deadline).await,
        };
        let state = match outcome {
            TargetedStopOutcome::Retiring | TargetedStopOutcome::Quarantined => {
                StreamState::Stopping
            }
            TargetedStopOutcome::NotStarted | TargetedStopOutcome::NotTarget => state,
            TargetedStopOutcome::Released => self.inner.lock().state,
        };
        Ok(StopResult {
            state,
            attempt_id: Some(target),
            outcome: Some(outcome),
        })
    }

    /// Match `target` to the identity it names, current or retained, and apply its
    /// first-match effects with the ledger transition.
    fn accept_targeted(
        &self,
        inner: &mut Inner,
        target: &StartAttemptId,
        cause: StopCause,
    ) -> Option<Found> {
        let (record, held) = if let Some(owner) = inner
            .attempt_owner
            .as_ref()
            .filter(|owner| owner.id == *target)
        {
            (Arc::clone(&owner.record), Held::Owner(Arc::clone(owner)))
        } else if let Some(legacy) = inner
            .legacy_stream
            .as_ref()
            .filter(|legacy| legacy.id == *target)
        {
            (Arc::clone(&legacy.record), Held::Legacy)
        } else if let Some(record) = inner.retiring.as_ref().and_then(|slot| {
            slot.retained_record()
                .filter(|record| record.id == *target)
                .cloned()
        }) {
            (record, Held::Retained)
        } else {
            // An unwound end with no slot to hold it: the Stop returns through it.
            return inner.stop_ledger.pending_record(target).map(Found::Ending);
        };
        let accepted_at = std::time::Instant::now();
        let found = inner.stop_ledger.accept(&record, cause);
        if let Found::Held { first, .. } = &found {
            let retained = matches!(held, Held::Retained);
            inner.cut_in_media(retained, accepted_at);
            if *first {
                match held {
                    Held::Owner(owner) => {
                        owner.cancel_initial();
                        inner.clear_for_stop();
                    }
                    Held::Legacy => inner.clear_for_stop(),
                    Held::Retained => {}
                }
            }
            // The Apply verdict, then what it owes, before this section's edge
            // (r18 B2.4 rule 4): every held acceptance, the first or not.
            inner.stop_ledger.change.stop_accepted(&found);
            self.announce_owed_locked(inner);
            // Every acceptance re-derives the projection, so the first one that
            // cuts the step holding the identity (an operator upgrade included)
            // projects Stopping from Idle, Starting or a stale Streaming in this
            // section. Attribution and the duplicate's reply are unchanged.
            let (base, step) = (inner.state, inner.holding_step());
            self.project(inner, base, step);
            if *first {
                if !retained {
                    self.arm_stop_deadline(&record);
                }
                self.publish_authority(inner);
            }
        }
        Some(found)
    }
}

impl Engine {
    pub(super) fn stop_publication_deadline(&self) -> Instant {
        let limit = super::retirement::NATIVE_RETIREMENT_LIMIT;
        #[cfg(test)]
        let limit = self.runner.seams.retirement_limit.lock().unwrap_or(limit);
        Instant::now() + limit
    }

    pub(super) fn arm_stop_deadline(&self, record: &Arc<StopRecord>) {
        let mut armed = record.deadline.lock();
        if armed.is_some() || record.published().is_some() {
            return;
        }
        let record = Arc::downgrade(record);
        *armed = self
            .runner
            .deadline(self.stop_publication_deadline(), move |engine| {
                let Some(record) = record.upgrade() else {
                    return;
                };
                let mut inner = engine.inner.lock();
                if inner
                    .current_record()
                    .is_some_and(|current| Arc::ptr_eq(current, &record))
                {
                    if !record.accepted() && record.published().is_none() {
                        engine.settle_legacy_stop_change(&mut inner);
                    }
                    engine.quarantine_current(&mut inner);
                } else if inner
                    .retiring
                    .as_ref()
                    .and_then(|slot| slot.retained_record())
                    .is_some_and(|current| Arc::ptr_eq(current, &record))
                {
                    engine.expire_matched_slot(&mut inner);
                }
            });
    }

    pub(super) fn quarantine_current(&self, inner: &mut Inner) {
        let Some(identity) = inner.current_identity() else {
            return;
        };
        if identity.0.published().is_some() {
            return;
        }
        if let Some(session) = &inner.session {
            StopMedia::from_session(session).close();
        }
        if let Some((token, _)) = &inner.rebuild_cancel {
            token.cancel();
        }
        inner.clear_for_stop();
        inner.write_state(StreamState::Stopping);
        let id = identity.0.id.clone();
        self.end_identity(
            inner,
            identity,
            StopOutcome::Quarantined,
            false,
            super::stop_ledger::Holder::KeptCurrent,
            |inner, settlement| {
                let attempt = settlement
                    .as_ref()
                    .map(|_| id)
                    .or_else(|| inner.attempt_id());
                Some(
                    Event::status(StreamState::Stopping, false, None)
                        .with_attempt(attempt)
                        .with_stop_settlement(settlement),
                )
            },
        );
        // Lifecycle can already be free, so no release of it is left to kick.
        self.runner.kick();
    }
}

/// The identity's published end, waited for until `deadline`. The wait is
/// registered before each sample, so a publication in between still wakes it.
async fn published_by(record: &StopRecord, deadline: Instant) -> TargetedStopOutcome {
    loop {
        let changed = record.changed.notified();
        let outcome = record.sample();
        if outcome != TargetedStopOutcome::Retiring || Instant::now() >= deadline {
            return outcome;
        }
        if tokio::time::timeout_at(deadline, changed).await.is_err() {
            return record.sample();
        }
    }
}

impl Inner {
    pub(super) fn quarantined(&self) -> bool {
        self.held_record()
            .is_some_and(|record| record.published() == Some(StopOutcome::Quarantined))
    }

    /// Whether a Stop accepted on the exact identity the engine holds (current,
    /// or retained by its slot) cuts into `path`: the one rule every cut-in,
    /// verdict and admission check reads. Any cause cuts a launch, an Apply or a
    /// live layout write (owner R2); camera paths cut in on an operator Stop
    /// alone until the camera cut-in PR, which changes only that arm.
    pub(super) fn stop_cuts_in(&self, path: CutIn) -> bool {
        self.held_record()
            .is_some_and(|record| record.cuts_in(path))
    }

    /// The camera paths' check, under the name their callers use.
    pub(super) fn operator_stop_matched(&self) -> bool {
        self.stop_cuts_in(CutIn::Camera)
    }

    /// The change in flight: a capture recovery registers `capture_transition`
    /// when it claims; any other change is an Apply. It names only the change
    /// that projected its current identity Idle; no cut-in check reads it.
    pub(super) fn change_kind(&self) -> CutIn {
        if self.capture_transition.is_some() {
            CutIn::Camera
        } else {
            CutIn::Apply
        }
    }

    fn clear_for_stop(&mut self) {
        self.intent.clear_transaction();
        self.intent.projection_diverged = false;
        self.cancel_capture_transition();
    }

    /// A cutting Stop closes its matched identity's media only: a retained one's
    /// is its slot's; a current one's is its rebuild, session and old graph. The
    /// rebuild is cut by its launch's rule; the media (egress, audio actuators,
    /// the mix fence) are camera paths, closed by an operator Stop alone.
    fn cut_in_media(&self, retained: bool, accepted_at: std::time::Instant) {
        if !retained {
            if let Some((token, path)) = &self.rebuild_cancel {
                if self.stop_cuts_in(*path) {
                    token.cancel();
                }
            }
        }
        if !self.stop_cuts_in(CutIn::Camera) {
            return;
        }
        if !retained {
            if let Some(session) = &self.session {
                use cerastream_core::config::RelayProtocol;
                let media = StopMedia::from_session(session);
                if !media.egress.sends_closed.load(Ordering::Acquire)
                    && self.state == StreamState::Streaming
                    && !self.launching()
                    && !self.change_in_flight
                    && self.settled_encode_generation == self.counter
                    && self.retiring.is_none()
                    && session.spool.is_none()
                    && session.transport_cfg.limit_send_wait
                    && matches!(
                        session.relay_protocol,
                        RelayProtocol::Srt | RelayProtocol::Srtla
                    )
                    && session.egress.healthy_for_tail(&session.reconnect_request)
                {
                    *media.egress.operator_stop.lock() = Some(accepted_at);
                }
                media.close_admission();
            }
        }
        if let Some(slot) = &self.retiring {
            slot.cut_in_media();
        }
    }
}

pub(super) struct StopMedia {
    egress: super::egress::EgressHandles,
    audio_stop: Arc<std::sync::atomic::AtomicBool>,
    mix: Option<Arc<super::audio_mix::Fence>>,
}

impl StopMedia {
    pub(super) fn from_session(session: &super::Session) -> Self {
        Self {
            egress: session.egress.clone(),
            audio_stop: Arc::clone(&session.audio_stop),
            mix: session
                .audio_mix
                .as_ref()
                .map(super::audio_mix::ProgramAudioMix::admission),
        }
    }

    pub(super) fn close(&self) {
        // Quarantine also revokes an operator finish already in progress.
        *self.egress.operator_stop.lock() = None;
        self.close_admission();
    }

    pub(super) fn close_admission(&self) {
        self.egress.sends_closed.store(true, Ordering::Release);
        self.egress.reconnect_cancel.cancel();
        self.audio_stop.store(true, Ordering::Release);
        if let Some(mix) = &self.mix {
            mix.retire();
        }
    }
}

/// Publish `inner`'s authority facts on `bus` if they changed. Callers hold `inner`.
pub(crate) fn publish_authority(bus: &OnceLock<EventBus>, inner: &Inner) {
    if let Some(bus) = bus.get() {
        bus.publish_authority(inner.authority(), inner.live_proof());
    }
}
