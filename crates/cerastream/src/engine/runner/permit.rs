//! The lifecycle lock and its handoff to the runner: every release kicks it,
//! and a quiet holder re-kicks only a pass that lost lifecycle to it.

use super::*;

type Stamp = parking_lot::Mutex<Option<std::time::Instant>>;

#[derive(Default)]
struct HeldStamp {
    generation: u64,
    since: Option<std::time::Instant>,
}

/// The lifecycle lock. Releasing it kicks the runner, which may now take it.
pub(in crate::engine) struct Lifecycle {
    mutex: AsyncMutex<()>,
    runner: Arc<Runner>,
    /// When the current holder acquired the lock or last completed a step; only
    /// the holder and its own work write it, so a waiter never counts.
    held: Arc<parking_lot::Mutex<HeldStamp>>,
    /// When the change's READY trial began, the one native step a change runs
    /// before this lock; changes are claimed one at a time, so it has one slot.
    trial: Stamp,
}

pub(in crate::engine) struct LifecycleGuard<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    runner: &'a Runner,
    held: &'a parking_lot::Mutex<HeldStamp>,
}

impl Drop for LifecycleGuard<'_> {
    fn drop(&mut self) {
        // Cleared while still held, so it never erases the next holder's stamp.
        self.held.lock().since = None;
        drop(self.guard.take());
        self.runner.kick();
    }
}

/// The READY trial's stamp, cleared when the trial ends or unwinds.
pub(in crate::engine) struct TrialGuard<'a>(&'a Stamp);

impl Drop for TrialGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

/// A queued acquire. Dropped before it yields a guard, it first returns any permit
/// it was handed, then kicks: a pass may have lost lifecycle to that permit.
struct Queued<'a, F> {
    acquire: Option<Pin<Box<F>>>,
    runner: &'a Runner,
}

impl<F> Drop for Queued<'_, F> {
    fn drop(&mut self) {
        if let Some(acquire) = self.acquire.take() {
            drop(acquire);
            self.runner.kick();
        }
    }
}

/// A quiet hold: no kick on release unless a pass lost lifecycle to it.
pub(in crate::engine) struct QuietGuard<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    runner: &'a Runner,
    held: &'a parking_lot::Mutex<HeldStamp>,
}

impl Drop for QuietGuard<'_> {
    fn drop(&mut self) {
        self.held.lock().since = None;
        drop(self.guard.take());
        if self.runner.lost.swap(false, Ordering::AcqRel) {
            self.runner.kick();
        }
    }
}

impl Lifecycle {
    pub(in crate::engine) fn new(runner: Arc<Runner>) -> Self {
        Self {
            mutex: AsyncMutex::new(()),
            runner,
            held: Arc::new(parking_lot::Mutex::default()),
            trial: Stamp::new(None),
        }
    }

    /// Every acquisition ends here, once the mutex is ours.
    fn acquired<'a>(&'a self, guard: MutexGuard<'a, ()>) -> MutexGuard<'a, ()> {
        let mut held = self.held.lock();
        held.generation = held.generation.wrapping_add(1);
        held.since = Some(std::time::Instant::now());
        guard
    }

    pub(in crate::engine) async fn lock(&self) -> LifecycleGuard<'_> {
        let mut queued = Queued {
            acquire: None,
            runner: &self.runner,
        };
        let guard = queued.acquire.insert(Box::pin(self.mutex.lock())).await;
        queued.acquire = None;
        LifecycleGuard {
            guard: Some(self.acquired(guard)),
            runner: &self.runner,
            held: &self.held,
        }
    }

    #[cfg(test)]
    pub(in crate::engine) fn try_lock(
        &self,
    ) -> Result<LifecycleGuard<'_>, tokio::sync::TryLockError> {
        Ok(LifecycleGuard {
            guard: Some(self.acquired(self.mutex.try_lock()?)),
            runner: &self.runner,
            held: &self.held,
        })
    }

    /// For run-loop ticks: released without a kick unless a pass lost to it.
    pub(in crate::engine) fn try_lock_quiet(&self) -> Option<QuietGuard<'_>> {
        Some(QuietGuard {
            guard: Some(self.acquired(self.mutex.try_lock().ok()?)),
            runner: &self.runner,
            held: &self.held,
        })
    }

    /// Blocking work can outlive its async waiter. Renew only its own hold.
    pub(in crate::engine) fn progress(&self) -> impl Fn() + Send + Sync + 'static {
        let held = Arc::clone(&self.held);
        let generation = held.lock().generation;
        move || {
            let mut held = held.lock();
            if held.generation == generation && held.since.is_some() {
                held.since = Some(std::time::Instant::now());
            }
        }
    }

    /// Stamp the change's READY trial until the returned guard drops.
    pub(in crate::engine) fn trial(&self) -> TrialGuard<'_> {
        *self.trial.lock() = Some(std::time::Instant::now());
        TrialGuard(&self.trial)
    }

    /// The older of the current holder's last progress and a running trial's start.
    pub(in crate::engine) fn stuck_since(&self) -> Option<std::time::Instant> {
        let held = self.held.lock().since;
        let trial = *self.trial.lock();
        held.into_iter().chain(trial).min()
    }

    /// For a pass with work: a failed attempt leaves the retry to the holder.
    pub(super) fn try_lock_for_runner(&self) -> Option<QuietGuard<'_>> {
        self.runner.lost.store(true, Ordering::Release);
        let guard = self.try_lock_quiet()?;
        self.runner.lost.store(false, Ordering::Release);
        Some(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn late_connect_progress_cannot_renew_a_new_holder() {
        let lifecycle = Lifecycle::new(Arc::new(Runner::default()));
        let first = lifecycle.lock().await;
        let report = lifecycle.progress();
        drop(first);

        let _second = lifecycle.lock().await;
        let second_since = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .expect("a timestamp one second earlier");
        lifecycle.held.lock().since = Some(second_since);
        report();

        assert_eq!(
            lifecycle.stuck_since(),
            Some(second_since),
            "a stale connect refreshed a different lifecycle holder"
        );
    }
}
