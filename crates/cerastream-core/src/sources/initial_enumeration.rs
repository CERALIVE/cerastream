//! Bounded readiness barrier for the monitor's first device enumeration.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Lift readiness as soon as the seed devices pass registry debounce, or at the bound.
pub const INITIAL_ENUMERATION_BOUND: Duration = Duration::from_secs(2);

pub(crate) type SettledLatch = Arc<(Mutex<bool>, Condvar)>;

#[derive(Clone)]
pub(crate) struct InitialEnumeration {
    settled: SettledLatch,
}

impl InitialEnumeration {
    pub(crate) fn new() -> Self {
        Self {
            settled: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    pub(crate) fn wait(&self, bound: Duration) -> bool {
        let (lock, cvar) = &*self.settled;
        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = cvar
            .wait_timeout_while(guard, bound, |settled| !*settled)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.settled.0.try_lock().is_ok_and(|settled| *settled)
    }

    pub(crate) fn seed_settles_at(&self, debounce: Duration) -> Instant {
        Instant::now() + debounce
    }

    pub(crate) fn raise(&self) {
        let (lock, cvar) = &*self.settled;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !*guard {
            *guard = true;
            cvar.notify_all();
        }
    }
}
