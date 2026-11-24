use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cerastream_ipc::error::EngineError;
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
}

impl AttemptOwner {
    pub(super) fn new(id: StartAttemptId, connection: StartConnection) -> Arc<Self> {
        Arc::new(Self {
            id,
            connection,
            cancelled: AtomicBool::new(false),
            committed: AtomicBool::new(false),
            settlement: parking_lot::Mutex::new(Settlement::Active),
        })
    }

    /// Claim cancellation under `inner`, the same lock used to commit Start.
    fn cancel_initial(&self) {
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
            }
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
