//! What Stop and the re-bind in flight on its mix tell each other: nothing opens once Stop
//! began, no wait outlives it, and Stop waits for the open it found under way.
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// How long Stop waits for an open. A card that delivers opens far sooner; one that does not
/// may take its probe and its bridge, longer than a config change may take to tear down.
const OPEN_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct State {
    retired: bool,
    opening: bool,
}

#[derive(Default)]
pub(in crate::engine) struct Fence {
    state: Mutex<State>,
    changed: Condvar,
}

/// An open under way, registered with Stop until dropped.
pub(super) struct Opening<'a>(&'a Fence);

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.0.state.lock().opening = false;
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

    /// Wait for the open that was under way, so its capture is known and can be closed. One
    /// that takes longer finds the mix retired and closes what it opened itself.
    pub(super) fn wait_opened(&self, retained: bool) {
        let deadline = Instant::now() + OPEN_WAIT;
        let mut state = self.state.lock();
        while state.opening {
            if retained {
                // The lifecycle worker owns the wait past the caller's deadline.
                self.changed.wait(&mut state);
            } else if self.changed.wait_until(&mut state, deadline).timed_out() {
                break;
            }
        }
    }

    /// Begin the one open a mix's turn allows at a time, unless the mix is retired.
    pub(super) fn open(&self) -> Option<Opening<'_>> {
        let mut state = self.state.lock();
        if state.retired {
            return None;
        }
        state.opening = true;
        Some(Opening(self))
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
