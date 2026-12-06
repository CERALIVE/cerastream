//! The lifecycle lock and its handoff to the runner: every release kicks it,
//! and a quiet holder re-kicks only a pass that lost lifecycle to it.

use super::*;

/// The lifecycle lock. Releasing it kicks the runner, which may now take it.
pub(in crate::engine) struct Lifecycle {
    mutex: AsyncMutex<()>,
    runner: Arc<Runner>,
}

pub(in crate::engine) struct LifecycleGuard<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    runner: &'a Runner,
}

impl Drop for LifecycleGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.runner.kick();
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
}

impl Drop for QuietGuard<'_> {
    fn drop(&mut self) {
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
        }
    }

    pub(in crate::engine) async fn lock(&self) -> LifecycleGuard<'_> {
        let mut queued = Queued {
            acquire: None,
            runner: &self.runner,
        };
        let guard = queued.acquire.insert(Box::pin(self.mutex.lock())).await;
        queued.acquire = None;
        LifecycleGuard {
            guard: Some(guard),
            runner: &self.runner,
        }
    }

    #[cfg(test)]
    pub(in crate::engine) fn try_lock(
        &self,
    ) -> Result<LifecycleGuard<'_>, tokio::sync::TryLockError> {
        Ok(LifecycleGuard {
            guard: Some(self.mutex.try_lock()?),
            runner: &self.runner,
        })
    }

    /// For run-loop ticks: released without a kick unless a pass lost to it.
    pub(in crate::engine) fn try_lock_quiet(&self) -> Option<QuietGuard<'_>> {
        Some(QuietGuard {
            guard: Some(self.mutex.try_lock().ok()?),
            runner: &self.runner,
        })
    }

    /// For a pass with work: a failed attempt leaves the retry to the holder.
    pub(super) fn try_lock_for_runner(&self) -> Option<QuietGuard<'_>> {
        self.runner.lost.store(true, Ordering::Release);
        let guard = self.try_lock_quiet()?;
        self.runner.lost.store(false, Ordering::Release);
        Some(guard)
    }
}
