//! The Apply's terminal exits: `rollback_failed` that settles the engine on
//! Idle, the exit an accepted Stop's cut-in takes, and the one section that
//! announces what the change's verdict owes.

use super::*;
use crate::engine::stop_ledger::verdict::{Terminal, REASON_INTERNAL_ERROR};

/// Test seam: panic this engine's change once it reaches `stage`, once.
#[cfg(test)]
pub(in crate::engine) static CHANGE_PANIC: Mutex<Vec<(usize, &'static str)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
pub(in crate::engine) fn change_panic(engine: &Engine, stage: &'static str) {
    let key = std::ptr::from_ref(engine) as usize;
    let armed = {
        let mut armed = CHANGE_PANIC.lock();
        armed
            .iter()
            .position(|(owner, at)| *owner == key && *at == stage)
            .map(|index| armed.remove(index))
    };
    assert!(armed.is_none(), "injected change panic at {stage}");
}

#[cfg(test)]
type ClaimBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Test seam: hold this engine's next change right after its claim, once.
#[cfg(test)]
pub(in crate::engine) static CLAIM_HELD: Mutex<Vec<(usize, ClaimBarrier)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(super) async fn reach_claimed(engine: &Engine) {
    let key = std::ptr::from_ref(engine) as usize;
    let held = {
        let mut held = CLAIM_HELD.lock();
        held.iter()
            .position(|(owner, _)| *owner == key)
            .map(|index| held.remove(index).1)
    };
    if let Some((entered, resume)) = held {
        let _ = entered.send(());
        let _ = resume.await;
    }
}

/// Polls the work after `applying`, turning a panic into `Err` so the Apply
/// still ends the attempt it published `applying` for.
pub(super) struct Unwinding<F>(pub(super) std::pin::Pin<Box<F>>);

impl<F: std::future::Future> std::future::Future for Unwinding<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let work = self.get_mut().0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.poll(cx))) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(output)) => std::task::Poll::Ready(Ok(output)),
            Err(panic) => std::task::Poll::Ready(Err(panic)),
        }
    }
}

enum Announcement {
    Live,
    Ending,
}

/// The one announcing section (r18 B2.4): publish the terminal the verdict
/// owes, then mark it, in the caller's `inner` hold. A publish that unwinds
/// leaves it owed, and nothing goes out twice.
fn announce_owed(
    bus: &std::sync::OnceLock<cerastream_ipc::EventBus>,
    inner: &mut Inner,
    mode: Announcement,
) {
    let Some((attempt, terminal)) = inner.stop_ledger.change.owed() else {
        return;
    };
    if let Some(bus) = bus.get() {
        let result = Event::config_change(attempt, terminal.phase, terminal.reason);
        let status = match (mode, terminal.phase) {
            (Announcement::Live, ConfigChangePhase::Applied | ConfigChangePhase::Reverted)
                if inner.state == StreamState::Streaming =>
            {
                inner.program_status()
            }
            _ => None,
        };
        publish_result(bus, inner, result, status);
    }
    inner.stop_ledger.change.mark_announced();
}

fn publish_result(
    bus: &cerastream_ipc::EventBus,
    inner: &Inner,
    result: Event,
    status: Option<Event>,
) {
    if let (Some(session), Some(status)) = (&inner.session, status) {
        // Program EOS is recorded at posting, even while the session still looks
        // Playing. Sample native state before this lock, then order both sends
        // against that post. A lost camera on a running graph is not an end.
        let state = session.picture.graph.state.lock();
        if !state.ended && !state.retired {
            bus.publish_pair(result, status);
            return;
        }
    }
    bus.publish(result);
}

/// The last holder of a change's claim is gone: what its verdict owes goes
/// out, then the verdict (`internal_error` for one still undecided).
pub(super) fn release_change(
    bus: &std::sync::OnceLock<cerastream_ipc::EventBus>,
    inner: &mut Inner,
    attempt: &str,
) {
    announce_owed(bus, inner, Announcement::Live);
    if let (Some(bus), Some(owed)) = (bus.get(), inner.stop_ledger.change.release(attempt)) {
        bus.publish(Event::config_change(attempt, owed.phase, owed.reason));
    }
}

/// The reply a final verdict gives, with the state the engine projects: a Stop
/// that retired the stream after `applied` or `reverted` reads stopping or idle.
fn change_result(attempt: &str, terminal: Terminal, inner: &Inner) -> ChangeConfigResult {
    inner.rebuild.stage(
        "terminal",
        &format!("{:?}", terminal.phase),
        terminal.reason.as_deref().unwrap_or(""),
        "",
    );
    ChangeConfigResult {
        attempt_id: attempt.to_string(),
        phase: terminal.phase,
        state: inner.state,
        locked_size: terminal.locked_size,
        reason: terminal.reason,
    }
}

impl Engine {
    /// The caller holds lifecycle custody again after a failed inset undo.
    pub(super) async fn recover_layout(
        &self,
        attempt_id: &str,
        reason: &str,
        generation: u64,
        target: Option<crate::engine::change_policy::KnownGoodTarget>,
        deadlines: ChangeDeadlines,
    ) -> ChangeConfigResult {
        if let Some(stopped) = self.change_stopped(attempt_id) {
            return stopped;
        }
        let safe = {
            let inner = self.inner.lock();
            inner.counter == generation && !inner.quarantined() && !inner.intent.unconfirmed
        };
        if safe && target.is_some() {
            return self
                .rollback(
                    attempt_id,
                    reason,
                    deadlines,
                    Rollback {
                        target,
                        primary: None,
                    },
                    None,
                )
                .await;
        }
        let terminal = self.end_unrestored(attempt_id, reason);
        self.finish_change(&mut self.inner.lock(), attempt_id, terminal)
    }

    pub(super) fn keep_original(
        &self,
        inner: &mut Inner,
        attempt: &str,
        route: Option<&super::recovery::Route>,
        reason: &str,
    ) -> ChangeConfigResult {
        if inner.intent.unconfirmed {
            return self.unconfirmed_live(inner, attempt, route, reason);
        }
        let original = Terminal {
            phase: ConfigChangePhase::Reverted,
            reason: Some(reason.into()),
            locked_size: inner
                .current_params
                .as_ref()
                .and_then(|p| p.locked_size.clone()),
        };
        let result = inner.stop_ledger.change.decide(attempt, original);
        self.finish_change(inner, attempt, result)
    }

    pub(super) fn unconfirmed_live(
        &self,
        inner: &mut Inner,
        attempt: &str,
        route: Option<&super::recovery::Route>,
        cause: &str,
    ) -> ChangeConfigResult {
        cerastream_core::jlog!(
            Warning,
            "change-config {attempt}: {cause}; keeping live program without picture confirmation"
        );
        let result = inner.stop_ledger.change.decide(
            attempt,
            Terminal {
                phase: ConfigChangePhase::RollbackFailed,
                reason: Some("picture_unconfirmed_live".into()),
                locked_size: None,
            },
        );
        if result != Terminal::stopped() {
            self.known_good.lock().forget_candidate();
            // Keeping the original graph must not replace its full layout with
            // a temporary stand-in. Only a new graph owns a new trial.
            if cause != crate::engine::change_policy::REASON_NO_CAMERA || !inner.intent.unconfirmed
            {
                inner.remember_trial();
            }
            if let Some(route) = route {
                route.settle(inner, None);
            }
            inner.report_suspension();
            inner.settle_claimed();
        }
        self.finish_change(inner, attempt, result)
    }

    /// Stop can announce even an installed layout before it projects Stopping.
    pub(in crate::engine) fn announce_owed_locked(&self, inner: &mut Inner) {
        self.announce_change(inner, Announcement::Ending);
    }

    pub(super) fn announce_live_change(&self, inner: &mut Inner) {
        self.announce_change(inner, Announcement::Live);
    }

    fn announce_change(&self, inner: &mut Inner, mode: Announcement) {
        #[cfg(test)]
        if inner.stop_ledger.change.owed().is_some() {
            change_panic(self, "announce");
        }
        announce_owed(&self.bus, inner, mode);
    }

    /// The reply for `attempt`'s final verdict, announcing what it still owes
    /// first; a Stop's `stopped` also moves a graphless identity to its slot.
    pub(in crate::engine) fn finish_change(
        &self,
        inner: &mut Inner,
        attempt: &str,
        terminal: Terminal,
    ) -> ChangeConfigResult {
        // The verdict, once final, is the reply: the RPC and the event agree.
        let terminal = inner
            .stop_ledger
            .change
            .settled(attempt)
            .unwrap_or(terminal);
        if terminal == Terminal::stopped() {
            return self.stopped_exit(inner, attempt, terminal);
        }
        self.announce_live_change(inner);
        change_result(attempt, terminal, inner)
    }

    /// Terminal escalation: publish `rollback_failed` FIRST (so a consumer — and
    /// todo 12's renderer — sees the honest cause before anything else reacts),
    /// then settle the engine on Idle. A stopped stream is the truthful state; a
    /// silent dead pipeline is not. The verdict is installed in the first hold,
    /// before any effect, so a Stop accepted after it cannot rewrite it.
    pub(super) async fn terminal_idle(
        &self,
        attempt_id: &str,
        reason: &str,
        deadline: Option<Instant>,
    ) -> ChangeConfigResult {
        let terminal = Terminal {
            locked_size: None,
            phase: ConfigChangePhase::RollbackFailed,
            reason: Some(reason.to_string()),
        };
        {
            let mut inner = self.inner.lock();
            if let Err(decided) = inner
                .stop_ledger
                .change
                .reserve_install(attempt_id, terminal.clone())
            {
                return self.stopped_exit(&mut inner, attempt_id, decided);
            }
            inner.session = None;
            inner.current_params = None;
            self.project(
                &mut inner,
                StreamState::Idle,
                crate::engine::lifecycle::Step::Ending,
            );
        }
        #[cfg(test)]
        self.runner.seams.terminal_handoff().await;
        self.settle_terminal_audio(deadline).await;
        self.known_good.lock().forget_candidate();
        // The terminal, then the edge that ends the stream, in one hold (B2.4
        // rule 4). The edge is derived and built like every other: a scoped
        // identity's Stopping keeps its attempt.
        let mut inner = self.inner.lock();
        self.announce_owed_locked(&mut inner);
        let state = self.publish_terminal(&mut inner);
        inner
            .rebuild
            .stage("terminal", "rollback_failed", reason, reason);
        ChangeConfigResult {
            attempt_id: attempt_id.to_string(),
            phase: terminal.phase,
            state,
            locked_size: terminal.locked_size,
            reason: terminal.reason,
        }
    }

    pub(in crate::engine) fn change_stopped(&self, attempt: &str) -> Option<ChangeConfigResult> {
        self.change_stopped_locked(&mut self.inner.lock(), attempt)
    }

    /// The verdict went final before the Apply decided it: a Stop won, and its
    /// terminal went out in the accepting section.
    pub(super) fn change_stopped_locked(
        &self,
        inner: &mut crate::engine::Inner,
        attempt: &str,
    ) -> Option<ChangeConfigResult> {
        let decided = inner.stop_ledger.change.settled(attempt)?;
        Some(self.stopped_exit(inner, attempt, decided))
    }

    /// A Stop's exit: a graphless identity moves into the slot that proves its
    /// release, and the reply carries the verdict.
    fn stopped_exit(
        &self,
        inner: &mut crate::engine::Inner,
        attempt: &str,
        decided: Terminal,
    ) -> ChangeConfigResult {
        self.leave_to_stop(inner);
        change_result(attempt, decided, inner)
    }

    /// The work after `applying` unwound: a final verdict stands and is
    /// announced; an undecided one ends the stream as unrestored, or settles
    /// Idle when no graph is left.
    pub(super) async fn change_unwound(&self, attempt: &str) -> ChangeConfigResult {
        let live = {
            let mut inner = self.inner.lock();
            if let Some(terminal) = inner.stop_ledger.change.settled(attempt) {
                return self.finish_change(&mut inner, attempt, terminal);
            }
            inner.session.is_some()
        };
        if live {
            let terminal = self.end_unrestored(attempt, REASON_INTERNAL_ERROR);
            self.finish_change(&mut self.inner.lock(), attempt, terminal)
        } else {
            self.terminal_idle(attempt, REASON_INTERNAL_ERROR, None)
                .await
        }
    }

    /// A change that cannot restore its stream ends it (r18 B2.6), and returns
    /// its final verdict. Phase 1 decides `rollback_failed` and announces it
    /// under `inner`; a verdict already final keeps the stream. Phase 2 releases
    /// `inner` and retires the stream through its two sections, the meter
    /// called between them (A1). The retirement does not depend on the
    /// announcement: one that unwinds leaves the terminal owed, the stream is
    /// retired anyway, and the unwind then resumes for the change's own handler.
    pub(in crate::engine) fn end_unrestored(&self, attempt: &str, reason: &str) -> Terminal {
        let (terminal, announced) = {
            let mut inner = self.inner.lock();
            if let Some(terminal) = inner.stop_ledger.change.settled(attempt) {
                return terminal;
            }
            let terminal = inner.stop_ledger.change.decide(
                attempt,
                Terminal {
                    locked_size: None,
                    phase: ConfigChangePhase::RollbackFailed,
                    reason: Some(reason.to_string()),
                },
            );
            let announced = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.announce_owed_locked(&mut inner);
            }));
            (terminal, announced)
        };
        self.retire_current_stream(crate::engine::lifecycle::RetireFor::ChangeFailed);
        if let Err(unwound) = announced {
            std::panic::resume_unwind(unwound);
        }
        terminal
    }
}
