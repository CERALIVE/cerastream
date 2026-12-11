//! The lifecycle projection: one derivation of the state the engine projects
//! (`Inner::projection`), one writer of `inner.state` (`Inner::write_state`,
//! reached through `Engine::project` and by shutdown's quiet teardown), and one
//! builder of a plain status edge (`state_edge`, naming the scoped attempt).
//! Every section that moves the projection calls `project`; none assigns it on
//! its own. Next to it, the one derivation of the proof a publication carries
//! (`Inner::live_proof`), and the epoch that revokes it.

use std::sync::atomic::AtomicU64;
use std::sync::Weak;

use cerastream_core::liveness::FrameLiveness;
use cerastream_ipc::bus::ProofToken;
use cerastream_ipc::events::ActiveEncode;
use parking_lot::Mutex;

use super::*;

/// What a section's step does to the identity the engine holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::engine) enum Step {
    /// The identity continues on this path unless an accepted Stop cuts it.
    Path(CutIn),
    /// The identity is ending, whichever Stop was accepted.
    Ending,
}

impl Inner {
    /// The step holding the current identity now: its own launch until it
    /// commits (a stale recovery claim may mark a change in flight meanwhile),
    /// then the change in flight, else its exit.
    pub(in crate::engine) fn holding_step(&self) -> Step {
        Step::Path(if self.change_in_flight && !self.launching() {
            self.change_kind()
        } else {
            CutIn::Launch
        })
    }

    /// The one derivation of the projected state, from what the engine holds.
    /// Stopping while the held identity's accepted Stop owns its projection (its
    /// end is not yet a release) and the identity is retained in a slot, ending,
    /// or on a path the Stop cuts; never over a live graph the Stop has not
    /// reached, which the runner's exit projects. Otherwise the step's `base`.
    pub(in crate::engine) fn projection(&self, base: StreamState, step: Step) -> StreamState {
        if self.quarantined() {
            return StreamState::Stopping;
        }
        let stopping = self.held_record().is_some_and(|record| {
            record.owns_projection()
                && (self.current_record().is_none()
                    || match step {
                        Step::Ending => true,
                        Step::Path(path) => record.cuts_in(path),
                    })
        });
        let live = base == StreamState::Streaming && self.session.is_some();
        if stopping && !live {
            StreamState::Stopping
        } else {
            base
        }
    }

    /// The quiet half of the one state writer: a change of state value first
    /// advances the epoch, revoking any proof a reader holds, then writes.
    pub(in crate::engine) fn write_state(&mut self, state: StreamState) {
        if self.state != state {
            self.proofs.revoke();
        }
        self.state = state;
    }

    /// Claim the change in flight. The claim revokes any proof a reader holds.
    pub(in crate::engine) fn claim_in_flight(&mut self) {
        self.change_in_flight = true;
        self.proofs.revoke();
    }

    /// Settle the generation a claimed change rebuilt (W2): only under that claim,
    /// so a proof derived once the claim clears names a settled generation.
    pub(in crate::engine) fn settle_claimed(&mut self) {
        debug_assert!(
            self.change_in_flight,
            "W2: a claimed settle runs under its claim"
        );
        self.settled_encode_generation = self.counter;
    }

    /// The one derivation of the proof a publication carries (W1): only for the
    /// settled live owner (Streaming, no change in flight, its generation settled,
    /// its session held), so a provisional frame and every other state carry none.
    /// The same proof comes back until the stream, generation or epoch moves, so
    /// republishing unchanged inputs rebuilds nothing.
    pub(in crate::engine) fn live_proof(&self) -> Option<ProofToken> {
        if self.state != StreamState::Streaming
            || self.change_in_flight
            || self.settled_encode_generation != self.counter
        {
            return None;
        }
        let session = self.session.as_ref()?;
        let at = self.proofs.epoch.load(Ordering::Acquire);
        let mut memo = self.proofs.memo.lock();
        if let Some(proof) = memo.as_ref().filter(|proof| {
            proof.at == at
                && proof.generation == self.counter
                && self.is_current_stream(&proof.stream)
        }) {
            return Some(Arc::clone(proof) as ProofToken);
        }
        let (stream, _) = self.current_stream()?;
        let proof = Arc::new(LiveProof {
            stream,
            generation: self.counter,
            at,
            epoch: Arc::clone(&self.proofs.epoch),
            template: Mutex::new(session.active_encode()),
            produced: Arc::downgrade(&session.produced),
            input_codec: Arc::downgrade(&session.input_codec),
            liveness: Arc::downgrade(&session.liveness),
            pipeline: session.pipeline.downgrade(),
            origin: session.origin,
        });
        *memo = Some(Arc::clone(&proof));
        Some(proof)
    }

    /// Bring the current proof's template up to `encode`, the session's
    /// `active_encode` as the heartbeat built it under `inner`. The fields only
    /// `inner` holds are last-sampled telemetry, as of the latest heartbeat that
    /// ran, with no wall-clock bound.
    pub(in crate::engine) fn refresh_live_proof(&self, encode: &ActiveEncode) {
        let memo = self.proofs.memo.lock();
        if let Some(proof) = memo
            .as_ref()
            .filter(|proof| proof.current() && proof.generation == self.counter)
        {
            *proof.template.lock() = encode.clone();
        }
    }
}

/// The epoch every change of state value and every change claim advances, and
/// the memo of the proof the current cut carries.
#[derive(Default)]
pub(in crate::engine) struct Proofs {
    epoch: Arc<AtomicU64>,
    memo: Mutex<Option<Arc<LiveProof>>>,
}

impl Proofs {
    /// Revoke every proof derived so far; a reader checks the epoch after sampling.
    pub(in crate::engine) fn revoke(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// The engine's proof that a cut's stream is its settled live owner, with what
/// the authority reader needs to sample the encode without `inner` (W3). It holds
/// the graph only weakly, so a retired graph is never kept alive.
pub(in crate::engine) struct LiveProof {
    stream: StartAttemptId,
    generation: u64,
    /// The epoch this proof was derived at.
    at: u64,
    epoch: Arc<AtomicU64>,
    /// `active_encode` as `inner` last built it, for the fields only `inner` holds.
    template: Mutex<ActiveEncode>,
    produced: Weak<AtomicU64>,
    input_codec: Weak<Mutex<Option<String>>>,
    liveness: Weak<FrameLiveness>,
    pipeline: gst::glib::WeakRef<gst::Pipeline>,
    origin: std::time::Instant,
}

impl LiveProof {
    /// No state change or claim has revoked this proof since it was derived.
    pub(in crate::engine) fn current(&self) -> bool {
        self.epoch.load(Ordering::Acquire) == self.at
    }

    /// The encode now: frames, input codec and `pipeline_playing` fresh from the
    /// graph's own shared state, the rest from the template. `None` once the
    /// graph is gone.
    pub(in crate::engine) fn sample(&self) -> Option<ActiveEncode> {
        let produced = self.produced.upgrade()?;
        let input_codec = self.input_codec.upgrade()?;
        let liveness = self.liveness.upgrade()?;
        let pipeline = self.pipeline.upgrade()?;
        let mut encode = self.template.lock().clone();
        encode.frames_emitted = Some(produced.load(Ordering::Relaxed));
        encode.input_codec = input_codec.lock().clone();
        encode.pipeline_playing = Some(super::super::reporting::producing(
            &pipeline,
            &liveness,
            self.origin,
        ));
        Some(encode)
    }
}

impl Engine {
    /// The only way a section moves the projection: derive it, then write it.
    pub(in crate::engine) fn project(
        &self,
        inner: &mut Inner,
        base: StreamState,
        step: Step,
    ) -> StreamState {
        let state = inner.projection(base, step);
        self.set_state(inner, state);
        state
    }

    /// The projection's writer. Entering Stopping publishes its edge here, in the
    /// caller's section, so no subscriber reads Streaming after a Stop reported
    /// retiring (R1). Any other state's edge carries its caller's payload and is
    /// published by that caller.
    fn set_state(&self, inner: &mut Inner, state: StreamState) {
        let entering = state == StreamState::Stopping && inner.state != StreamState::Stopping;
        inner.write_state(state);
        if entering {
            self.publish_lifecycle(inner, Self::state_edge(inner, state));
        }
    }

    /// A plain status edge for `state`, naming the scoped identity it projects:
    /// the current owner, or the one its slot still holds (never on Idle).
    pub(in crate::engine) fn state_edge(inner: &Inner, state: StreamState) -> Event {
        let attempt = inner.attempt_id().or_else(|| {
            inner
                .retiring
                .as_ref()
                .and_then(crate::engine::retirement::SessionRetirement::attempt_owner)
                .map(|owner| owner.id.clone())
        });
        Event::status(state, false, None).with_attempt(attempt)
    }

    /// A terminal section's one edge for an ending identity. A Stopping newly
    /// entered is published by the writer; any other state is published here
    /// once, built by `state_edge`. Returns the projected state.
    pub(in crate::engine) fn publish_terminal(&self, inner: &mut Inner) -> StreamState {
        let entering = inner.state != StreamState::Stopping;
        let state = self.project(inner, StreamState::Idle, Step::Ending);
        if !(entering && state == StreamState::Stopping) {
            self.publish_lifecycle(inner, Self::state_edge(inner, state));
        }
        state
    }
}
