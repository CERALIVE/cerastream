//! The Stop runner: one coalesced pass at a time on the blocking pool.
//!
//! A pass finalizes the slots no lifecycle holder waits on (identity-less fences
//! and the end an accepted Stop is owed), then retires exactly the identity an
//! accepted Stop names, all in one lifecycle hold. Passes are kicked by
//! acceptance, by every lifecycle release or cancelled acquire, and by every slot
//! task completing; each pass decides its own work.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use cerastream_ipc::messages::StreamState;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, Notify};
use tokio::time::Instant;

use super::Engine;

mod deadline;
mod pass;
mod permit;
pub(super) use permit::{Lifecycle, LifecycleGuard};

const IDLE: u8 = 0;
const PENDING: u8 = 1;
const RUNNING: u8 = 2;
const RUNNING_PENDING: u8 = 3;
const CLOSING: u8 = 4;
const CLOSED: u8 = 5;
const CLOSED_ACKED: u8 = 6;

pub(super) struct Runner {
    state: AtomicU8,
    installed: OnceLock<(tokio::runtime::Handle, Weak<Engine>)>,
    /// Signalled when a pass leaves the runner idle or acknowledges a close.
    pub(super) acked: Notify,
    /// Every retirement slot task signals here after storing its result.
    pub(super) changed: Arc<Notify>,
    /// A pass had work but found lifecycle taken; a quiet holder re-kicks on release.
    lost: AtomicBool,
    /// What the running pass found in step 0, to tell whether an unwind changed it.
    mark: parking_lot::Mutex<Option<PassMark>>,
    /// An unwound pass changed nothing and parked; the next tick retries it.
    parked: AtomicBool,
    /// The thread running a pass now: a restore it schedules waits for quiet.
    pass_thread: parking_lot::Mutex<Option<std::thread::ThreadId>>,
    /// Slot results stored whose completion kick has not landed yet: a pass may
    /// already have taken one, and the kick it still owes is not quiet.
    unkicked: AtomicUsize,
    /// Signalled when the last owed completion kick has landed.
    settled: Notify,
    #[cfg(test)]
    pub(super) seams: seams::Seams,
}

/// What a pass can change. An unwound pass whose mark is unchanged changed
/// nothing, so a fresh job would only repeat it. A slot result the pass took
/// (a failure included) is a change.
#[derive(PartialEq, Eq)]
pub(super) struct PassMark {
    token: u64,
    pending: bool,
    slot: Option<(usize, bool)>,
    identity: bool,
    state: StreamState,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(IDLE),
            installed: OnceLock::new(),
            acked: Notify::new(),
            changed: Arc::new(Notify::new()),
            lost: AtomicBool::new(false),
            mark: parking_lot::Mutex::new(None),
            parked: AtomicBool::new(false),
            pass_thread: parking_lot::Mutex::new(None),
            unkicked: AtomicUsize::new(0),
            settled: Notify::new(),
            #[cfg(test)]
            seams: seams::Seams::default(),
        }
    }
}

impl Runner {
    /// Called once, on the runtime that will serve, before serving; flushes an
    /// early kick. Off a runtime it installs nothing.
    pub(super) fn install(&self, engine: &Arc<Engine>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.installed.set((handle, Arc::downgrade(engine))).is_ok()
            && self.state.load(Ordering::Acquire) == PENDING
        {
            self.spawn();
        }
    }

    pub(super) fn kick(&self) {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let next = match state {
                IDLE => PENDING,
                RUNNING => RUNNING_PENDING,
                _ => return,
            };
            match self
                .state
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if state == IDLE {
                        self.spawn();
                    }
                    #[cfg(test)]
                    if state == RUNNING {
                        let kicked = self.seams.kicked_running.lock().take();
                        if let Some(kicked) = kicked {
                            let _ = kicked.send(());
                        }
                    }
                    return;
                }
                Err(now) => state = now,
            }
        }
    }

    fn spawn(&self) {
        let Some((handle, engine)) = self.installed.get() else {
            return;
        };
        let engine = Weak::clone(engine);
        let _job = handle.spawn_blocking(move || {
            if let Some(engine) = engine.upgrade() {
                engine.runner.run(&engine);
            }
        });
    }

    /// A slot task stored its result: wake its waiters and the runner. The pass
    /// finalizes only runner-owned slots; an ordinary end stays with its own
    /// waiter or the run-loop tick.
    pub(super) fn slot_completed(&self, store: impl FnOnce()) {
        self.unkicked.fetch_add(1, Ordering::AcqRel);
        store();
        self.changed.notify_waiters();
        #[cfg(test)]
        self.seams.before_completion_kick();
        self.kick();
        if self.unkicked.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.settled.notify_waiters();
        }
        #[cfg(test)]
        self.seams.completion_settled();
    }

    fn run(&self, engine: &Engine) {
        #[cfg(test)]
        self.seams.job_start();
        if self
            .state
            .compare_exchange(PENDING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Closed before this job started: it exits without work.
            return;
        }
        self.parked.store(false, Ordering::Release);
        loop {
            *self.mark.lock() = None;
            *self.pass_thread.lock() = Some(std::thread::current().id());
            let pass = PassEnd {
                runner: self,
                engine,
                finished: false,
            };
            #[cfg(test)]
            self.seams.pass_start();
            engine.stop_pass(self);
            if !pass.finish() {
                #[cfg(test)]
                self.seams.pass_exit();
                return;
            }
        }
    }

    /// Whether the caller runs inside this runner's pass.
    pub(super) fn in_pass(&self) -> bool {
        *self.pass_thread.lock() == Some(std::thread::current().id())
    }

    /// Resolves once no pass runs or is owed, counting the kick of a slot result
    /// already visible to a pass.
    pub(super) async fn quiet(&self) {
        loop {
            let acked = self.acked.notified();
            let settled = self.settled.notified();
            tokio::pin!(acked, settled);
            acked.as_mut().enable();
            settled.as_mut().enable();
            // One quiet point: the owed kicks are read before the state. A
            // completion's kick lands before its count drops (`slot_completed`),
            // so a zero read here makes the state read below show that kick.
            let owed = self.unkicked.load(Ordering::Acquire);
            #[cfg(test)]
            self.seams.between_quiet_reads().await;
            let idle = matches!(
                self.state.load(Ordering::Acquire),
                IDLE | CLOSED | CLOSED_ACKED
            );
            if idle && owed == 0 {
                return;
            }
            #[cfg(test)]
            {
                if idle {
                    self.seams.quiet_held();
                }
                self.seams.quiet_waiting();
            }
            tokio::select! {
                () = acked => {}
                () = settled => {}
            }
        }
    }

    /// The end-of-pass transition; true when a kick during the pass owes another.
    fn end_pass(&self) -> bool {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let (next, again) = match state {
                RUNNING => (IDLE, false),
                RUNNING_PENDING => (RUNNING, true),
                CLOSING => (CLOSED_ACKED, false),
                _ => return false,
            };
            match self
                .state
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if !again {
                        self.acked.notify_waiters();
                    }
                    return again;
                }
                Err(now) => state = now,
            }
        }
    }

    /// After an unwound pass: a fresh job redoes work the pass advanced, or serves
    /// a kick that arrived during it. One that changed nothing and was owed
    /// nothing would only repeat itself, so it parks until the next kick or tick
    /// instead of respawning back to back. Shutdown gets its acknowledgement.
    fn requeue(&self, progressed: bool) {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let next = match state {
                RUNNING_PENDING => PENDING,
                RUNNING if progressed => PENDING,
                RUNNING => IDLE,
                CLOSING => CLOSED_ACKED,
                _ => return,
            };
            match self
                .state
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if next == PENDING {
                        self.spawn();
                        return;
                    }
                    if next == IDLE {
                        self.parked.store(true, Ordering::Release);
                        cerastream_core::jlog!(
                            Error,
                            "stop pass unwound without progress; parked until the next kick or tick"
                        );
                    }
                    self.acked.notify_waiters();
                    return;
                }
                Err(now) => state = now,
            }
        }
    }

    /// The tick retries a pass parked after an unwind.
    pub(super) fn retry_parked(&self) {
        if self.parked.swap(false, Ordering::AcqRel) {
            self.kick();
        }
    }

    pub(super) fn closing(&self) -> bool {
        self.state.load(Ordering::Acquire) == CLOSING
    }

    /// Shutdown: no pass starts from here on. True while one is still running.
    pub(super) fn close(&self) -> bool {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let next = match state {
                IDLE | PENDING => CLOSED,
                RUNNING | RUNNING_PENDING => CLOSING,
                CLOSING => return true,
                _ => return false,
            };
            match self
                .state
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if next == CLOSED {
                        // A queued pass will never start now: whatever waits
                        // for quiet (a pass-scheduled restore) wakes here.
                        self.acked.notify_waiters();
                    }
                    return next == CLOSING;
                }
                Err(now) => state = now,
            }
        }
    }

    /// Wait for the running pass to stop at a step boundary, until `deadline`.
    pub(super) async fn acknowledged(&self, deadline: Instant) -> bool {
        loop {
            let acked = self.acked.notified();
            if self.state.load(Ordering::Acquire) == CLOSED_ACKED {
                return true;
            }
            if tokio::time::timeout_at(deadline, acked).await.is_err() {
                return self.state.load(Ordering::Acquire) == CLOSED_ACKED;
            }
        }
    }
}

/// Runs the end-of-pass transition on every exit, including an unwind.
struct PassEnd<'a> {
    runner: &'a Runner,
    engine: &'a Engine,
    finished: bool,
}

impl PassEnd<'_> {
    fn finish(mut self) -> bool {
        self.finished = true;
        // The marker goes before ownership does: once this pass leaves the
        // runner idle, a successor may register its own.
        *self.runner.pass_thread.lock() = None;
        let again = self.runner.end_pass();
        #[cfg(test)]
        self.runner.seams.after_handoff();
        again
    }
}

impl Drop for PassEnd<'_> {
    fn drop(&mut self) {
        // An unwound pass may leave its work half done: it requeues if it
        // changed anything. Its `inner` guards were dropped by the unwind.
        if !self.finished {
            *self.runner.pass_thread.lock() = None;
            #[cfg(test)]
            self.runner.seams.before_requeue();
            let mark = self.runner.mark.lock().take();
            let progressed = mark.is_some_and(|mark| mark != self.engine.inner.lock().pass_mark());
            self.runner.requeue(progressed);
        }
    }
}

#[cfg(test)]
pub(super) mod seams;
