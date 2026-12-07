//! What Stop and the native work in flight on its graph tell each other: nothing opens once
//! Stop began, no wait outlives it, and Stop waits for every open it found under way.
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// How long Stop waits for an open. A card that delivers opens far sooner; one that does not
/// may take its probe and its bridge, longer than a config change may take to tear down.
const OPEN_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct State {
    retired: bool,
    opening: usize,
}

#[derive(Default)]
pub(in crate::engine) struct Fence {
    state: Mutex<State>,
    changed: Condvar,
}

/// An open under way, registered with Stop until dropped.
pub(in crate::engine) struct Opening(Arc<Fence>);

impl Drop for Opening {
    fn drop(&mut self) {
        self.0.state.lock().opening -= 1;
        self.0.changed.notify_all();
    }
}

impl Fence {
    /// Nothing opens from here on, and every wait ends.
    pub(in crate::engine) fn retire(&self) {
        self.state.lock().retired = true;
        self.changed.notify_all();
    }

    pub(super) fn retired(&self) -> bool {
        self.state.lock().retired
    }

    /// Wait for the opens that were under way, so what they opened is known and can be closed.
    /// One that takes longer finds the fence retired and closes what it opened itself.
    pub(in crate::engine) fn wait_opened(&self, retained: bool) {
        self.wait_opened_until(retained, Self::deadline());
    }

    /// When a wait for opens begun now ends.
    pub(in crate::engine) fn deadline() -> Instant {
        Instant::now() + OPEN_WAIT
    }

    /// [`Self::wait_opened`], against a `deadline` another fence's wait shares.
    pub(in crate::engine) fn wait_opened_until(&self, retained: bool, deadline: Instant) {
        let mut state = self.state.lock();
        while state.opening != 0 {
            if retained {
                // The lifecycle worker owns the wait past the caller's deadline.
                self.changed.wait(&mut state);
            } else if self.changed.wait_until(&mut state, deadline).timed_out() {
                break;
            }
        }
    }

    /// Begin an open unless the fence is retired; a mix's turn allows one at a time.
    pub(in crate::engine) fn open(self: &Arc<Self>) -> Option<Opening> {
        let mut state = self.state.lock();
        if state.retired {
            return None;
        }
        state.opening += 1;
        Some(Opening(Arc::clone(self)))
    }

    /// Test seam: the opens under way, which a retained wait waits for.
    #[cfg(test)]
    pub(in crate::engine) fn openings(&self) -> usize {
        self.state.lock().opening
    }

    pub(super) fn wake(&self) {
        // Taken, so a wait between its look and its sleep does not miss this.
        drop(self.state.lock());
        self.changed.notify_all();
    }

    /// Whether `done` held by `deadline`; `false` at once when the mix is retired.
    pub(super) fn wait_until(&self, deadline: Instant, done: impl Fn() -> bool) -> bool {
        let mut state = self.state.lock();
        loop {
            if state.retired {
                return false;
            }
            if done() {
                return true;
            }
            if self.changed.wait_until(&mut state, deadline).timed_out() {
                return !state.retired && done();
            }
        }
    }
}
