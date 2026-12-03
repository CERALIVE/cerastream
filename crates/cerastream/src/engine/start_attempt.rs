use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{AuthorityView, StopCause, StopOutcome, StreamEnd};
use cerastream_ipc::messages::{StreamState, TargetedStopOutcome};
use cerastream_ipc::start_attempt::{
    CancelStart, PrepareStartResult, StartAttemptId, StartConnection,
};
use tokio::time::Instant;

use super::{Engine, Inner};

const ATTEMPT_TTL_MS: u64 = 30_000;
const ATTEMPT_CAPACITY: usize = 64;

#[derive(Default)]
pub(super) struct Reservations(HashMap<StartAttemptId, (StartConnection, Instant)>);

impl Reservations {
    fn prune(&mut self, now: Instant) {
        self.0.retain(|_, (_, expiry)| now < *expiry);
    }

    fn prepare(
        &mut self,
        connection: StartConnection,
        now: Instant,
    ) -> Result<PrepareStartResult, EngineError> {
        self.prune(now);
        if self.0.len() >= ATTEMPT_CAPACITY {
            return Err(EngineError::AttemptCapacity);
        }
        let attempt_id = new_id()?;
        match self.0.entry(attempt_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((connection, now + Duration::from_millis(ATTEMPT_TTL_MS)));
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(EngineError::AttemptCapacity);
            }
        }
        Ok(PrepareStartResult {
            attempt_id,
            expires_in_ms: ATTEMPT_TTL_MS,
        })
    }

    pub(super) fn check(
        &mut self,
        id: &StartAttemptId,
        connection: StartConnection,
    ) -> Result<(), EngineError> {
        self.prune(Instant::now());
        match self.0.get(id) {
            Some((current, _)) if *current == connection => Ok(()),
            _ => Err(EngineError::NotOwner),
        }
    }

    pub(super) fn consume(&mut self, id: &StartAttemptId) {
        self.0.remove(id);
    }

    pub(super) fn prune_now(&mut self) {
        self.prune(Instant::now());
    }

    /// Remove a prepared id that never started; returns whether it was reserved.
    pub(super) fn remove(&mut self, id: &StartAttemptId) -> bool {
        self.0.remove(id).is_some()
    }

    pub(super) fn release_connection(&mut self, connection: StartConnection) {
        self.0.retain(|_, (owner, _)| *owner != connection);
    }

    #[cfg(test)]
    pub(super) fn connection_for_test(&self, id: &StartAttemptId) -> StartConnection {
        self.0[id].0
    }
}

fn new_id() -> Result<StartAttemptId, EngineError> {
    // The Linux kernel supplies a fresh UUIDv4 on each read.
    let value = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map_err(|error| EngineError::Internal(format!("generate Start attempt ID: {error}")))?;
    StartAttemptId::try_from(value.trim_end().to_string())
        .map_err(|error| EngineError::Internal(error.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Settlement {
    Active,
    Retiring,
    Released,
    Quarantined,
}

pub(super) struct AttemptOwner {
    pub(super) id: StartAttemptId,
    connection: StartConnection,
    pub(super) cancelled: AtomicBool,
    pub(super) committed: AtomicBool,
    pub(super) settlement: parking_lot::Mutex<Settlement>,
    /// A targeted Stop already matched this identity; a duplicate is inert.
    pub(super) stop_requested: AtomicBool,
    mark: parking_lot::Mutex<StreamMark>,
}

/// What an ended stream reports: why it ended and how long it was live.
#[derive(Default)]
struct StreamMark {
    cause: Option<StopCause>,
    committed_at: Option<std::time::Instant>,
}

impl StreamMark {
    fn record_cause(&mut self, cause: StopCause) {
        self.cause.get_or_insert(cause);
    }

    fn mark_committed(&mut self) {
        self.committed_at
            .get_or_insert_with(std::time::Instant::now);
    }

    /// The end, with its effective cause frozen: a later Stop cannot rewrite it.
    fn end(&mut self, stream_id: StartAttemptId, outcome: StopOutcome) -> StreamEnd {
        StreamEnd {
            stream_id,
            outcome,
            cause: *self.cause.get_or_insert(StopCause::Engine),
            live_ms: self.committed_at.map_or(0, |at| {
                u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
            }),
        }
    }
}

impl AttemptOwner {
    pub(super) fn new(id: StartAttemptId, connection: StartConnection) -> Arc<Self> {
        Arc::new(Self {
            id,
            connection,
            cancelled: AtomicBool::new(false),
            committed: AtomicBool::new(false),
            settlement: parking_lot::Mutex::new(Settlement::Active),
            stop_requested: AtomicBool::new(false),
            mark: parking_lot::Mutex::new(StreamMark::default()),
        })
    }

    /// The first recorded cause wins.
    pub(super) fn record_cause(&self, cause: StopCause) {
        self.mark.lock().record_cause(cause);
    }

    pub(super) fn cause(&self) -> Option<StopCause> {
        self.mark.lock().cause
    }

    pub(super) fn mark_committed(&self) {
        self.mark.lock().mark_committed();
    }

    pub(super) fn end(&self, outcome: StopOutcome) -> StreamEnd {
        self.mark.lock().end(self.id.clone(), outcome)
    }

    /// What a Stop for this owner can report without waiting.
    pub(super) fn stop_outcome(&self) -> TargetedStopOutcome {
        let settlement = *self.settlement.lock();
        match settlement {
            Settlement::Released => TargetedStopOutcome::Released,
            Settlement::Quarantined => TargetedStopOutcome::Quarantined,
            Settlement::Active | Settlement::Retiring => TargetedStopOutcome::Retiring,
        }
    }

    /// Claim cancellation under `inner`, the same lock used to commit Start.
    pub(super) fn cancel_initial(&self) {
        if !self.committed.load(Ordering::Relaxed) {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    pub(super) fn release_result(&self) -> Result<(), EngineError> {
        let settlement = *self.settlement.lock();
        match settlement {
            Settlement::Released => Ok(()),
            Settlement::Quarantined => Err(EngineError::Internal(
                "Start attempt release is quarantined".into(),
            )),
            Settlement::Active | Settlement::Retiring => Err(EngineError::Internal(
                "Start attempt release is still retiring".into(),
            )),
        }
    }
}

/// The engine identity of an unscoped (legacy) Start, created at its claim.
pub(super) struct LegacyStream {
    pub(super) id: StartAttemptId,
    pub(super) stop_requested: bool,
    mark: StreamMark,
}

impl LegacyStream {
    pub(super) fn new() -> Result<Self, EngineError> {
        Ok(Self {
            id: new_id()?,
            stop_requested: false,
            mark: StreamMark::default(),
        })
    }

    pub(super) fn record_cause(&mut self, cause: StopCause) {
        self.mark.record_cause(cause);
    }

    pub(super) fn cause(&self) -> Option<StopCause> {
        self.mark.cause
    }

    pub(super) fn mark_committed(&mut self) {
        self.mark.mark_committed();
    }

    pub(super) fn end(&mut self, outcome: StopOutcome) -> StreamEnd {
        self.mark.end(self.id.clone(), outcome)
    }
}

impl Inner {
    pub(super) fn attempt_id(&self) -> Option<StartAttemptId> {
        self.attempt_owner.as_ref().map(|owner| owner.id.clone())
    }

    /// Called on terminal exit, never on a graph swap within the same stream.
    pub(super) fn finish_attempt(&mut self) {
        if let Some(owner) = self.attempt_owner.take() {
            if let Some(retiring) = self.retiring.as_mut() {
                retiring.track_attempt(owner);
            } else {
                *owner.settlement.lock() = Settlement::Released;
                self.last_end = Some(owner.end(StopOutcome::Released));
            }
        }
        self.finish_legacy();
    }

    /// End the legacy identity: a retained slot keeps it until release.
    pub(super) fn finish_legacy(&mut self) {
        if let Some(mut legacy) = self.legacy_stream.take() {
            if let Some(retiring) = self.retiring.as_mut() {
                retiring.track_legacy(legacy);
            } else {
                self.last_end = Some(legacy.end(StopOutcome::Released));
            }
        }
    }

    /// Whether `id` names the engine's current stream, compared without cloning.
    pub(super) fn is_current_stream(&self, id: &StartAttemptId) -> bool {
        let current = match (&self.attempt_owner, &self.legacy_stream) {
            (Some(owner), _) => Some(&owner.id),
            (None, Some(legacy)) => Some(&legacy.id),
            (None, None) => self
                .retiring
                .as_ref()
                .and_then(super::retirement::SessionRetirement::retained_id),
        };
        current == Some(id)
    }

    /// The engine's current stream: its owner, its legacy identity, or the
    /// identity its retained slot still holds.
    pub(super) fn current_stream(&self) -> Option<(StartAttemptId, Option<StopCause>)> {
        if let Some(owner) = self.attempt_owner.as_ref() {
            return Some((owner.id.clone(), owner.cause()));
        }
        if let Some(legacy) = self.legacy_stream.as_ref() {
            return Some((legacy.id.clone(), legacy.cause()));
        }
        self.retiring
            .as_ref()
            .and_then(super::retirement::SessionRetirement::retained_identity)
    }

    /// Nothing owns the program, a Start fence or a change.
    pub(super) fn vacant(&self) -> bool {
        self.state == StreamState::Idle
            && self.session.is_none()
            && self.retiring.is_none()
            && self.attempt_owner.is_none()
            && self.legacy_stream.is_none()
            && !self.change_in_flight
    }

    pub(super) fn authority(&self) -> AuthorityView {
        let (stream_id, stop_cause) = self.current_stream().unzip();
        AuthorityView {
            capture_transition_active: stream_id
                .as_ref()
                .is_some_and(|id| self.capture_transition_for(id)),
            stream_id,
            vacant: self.vacant(),
            stop_cause: stop_cause.flatten(),
            last_end: self.last_end.clone(),
        }
    }

    /// An untargeted Stop records `client` on whatever stream it stops.
    pub(super) fn record_untargeted_stop(&mut self) {
        if let Some(owner) = self.attempt_owner.as_ref() {
            owner.record_cause(StopCause::Client);
        } else if let Some(legacy) = self.legacy_stream.as_mut() {
            legacy.record_cause(StopCause::Client);
        } else if let Some(retiring) = self.retiring.as_mut() {
            retiring.record_cause(StopCause::Client);
        }
    }
}

impl Engine {
    pub(super) fn close_start_connection(&self, connection: StartConnection) {
        let mut inner = self.inner.lock();
        inner.reservations.release_connection(connection);
        if let Some(owner) = inner
            .attempt_owner
            .as_ref()
            .filter(|owner| owner.connection == connection)
        {
            // The tracked Start already owns partial-graph retirement. Only
            // claim its cancel bit here; Drop cannot await the release receipt.
            owner.cancel_initial();
        }
    }

    pub(super) fn prepare_start_impl(
        &self,
        connection: StartConnection,
    ) -> Result<PrepareStartResult, EngineError> {
        self.lifecycle_jobs.while_open(|| {
            self.inner
                .lock()
                .reservations
                .prepare(connection, Instant::now())
        })
    }

    pub(super) async fn cancel_start_impl(
        &self,
        request: CancelStart,
    ) -> Result<CancelStart, EngineError> {
        let owner = {
            let mut inner = self.inner.lock();
            inner.reservations.prune(Instant::now());
            if inner.reservations.0.remove(&request.attempt_id).is_some() {
                return Ok(request);
            }
            if let Some(owner) = inner
                .attempt_owner
                .as_ref()
                .filter(|owner| owner.id == request.attempt_id)
            {
                owner.cancel_initial();
                Arc::clone(owner)
            } else {
                inner
                    .retiring
                    .as_ref()
                    .and_then(|retiring| retiring.attempt_owner())
                    .filter(|owner| owner.id == request.attempt_id)
                    .cloned()
                    .ok_or(EngineError::NotOwner)?
            }
        };

        let deadlines = *self.change_deadlines.lock();
        {
            let _lifecycle = self.lifecycle.lock().await;
            let still_current = self
                .inner
                .lock()
                .attempt_owner
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &owner));
            if still_current {
                self.retire_scoped_stream();
            }
            let retiring_this_attempt = self
                .inner
                .lock()
                .retiring
                .as_ref()
                .and_then(|retiring| retiring.attempt_owner())
                .is_some_and(|retiring| Arc::ptr_eq(retiring, &owner));
            if retiring_this_attempt {
                let _outcome = self.teardown_bounded(deadlines.teardown()).await;
            }
        }
        owner.release_result()?;
        Ok(request)
    }
}
