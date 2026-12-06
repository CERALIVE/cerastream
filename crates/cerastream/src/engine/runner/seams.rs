//! No seam parks while holding `inner`: worker tasks lock it synchronously, so a
//! parked holder would block them and strand whatever waits in their LIFO slot.
//! A seam under `inner` records; a parking seam holds at most `lifecycle`, whose
//! waiters yield.

use std::sync::mpsc;

use cerastream_ipc::start_attempt::StartAttemptId;
use parking_lot::Mutex;

pub(in crate::engine) type Hold = (mpsc::Sender<()>, mpsc::Receiver<()>);

#[derive(Default)]
pub(in crate::engine) struct Seams {
    /// Park the next pass before it does anything.
    pub(in crate::engine) pass_start: Mutex<Option<Hold>>,
    /// Unwind the next pass right after its start.
    pub(in crate::engine) unwind_pass: Mutex<Option<mpsc::Sender<()>>>,
    /// Record that the next pass took lifecycle in step 0 (under `inner`).
    pub(in crate::engine) holding_step0: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next pass right after its step-0 section, holding lifecycle
    /// only if it took it there.
    pub(in crate::engine) after_step0: Mutex<Option<Hold>>,
    /// Park an unwound pass before its requeue.
    pub(in crate::engine) before_requeue: Mutex<Option<Hold>>,
    /// Unwind the next end between preparing and committing its claim.
    pub(in crate::engine) fail_before_claim: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next handback task before it waits for its native release.
    pub(in crate::engine) handback: Mutex<Option<Hold>>,
    /// Record, as the next reaper replies to an idle reload (under `inner`),
    /// whether the Bus already holds the vacancy.
    pub(in crate::engine) before_reload_reply: Mutex<Option<mpsc::Sender<bool>>>,
    /// Park the next launch before its graph admission.
    pub(in crate::engine) before_admission:
        Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Park the next supervision tick while it holds lifecycle quietly.
    pub(in crate::engine) tick_holding: Mutex<Option<Hold>>,
    /// Park a failed legacy launch between `fail_idle`'s two sections.
    pub(in crate::engine) failed_start_between: Mutex<Option<Hold>>,
    /// Park terminal Apply between its Idle section and the slot handoff.
    pub(in crate::engine) terminal_handoff:
        Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Park the next pass whose step-1 snapshot targets exactly this identity
    /// (`None`: a pass with no target).
    pub(in crate::engine) after_snapshot: Mutex<Option<(Option<StartAttemptId>, Hold)>>,
    /// Unwind the next end publication after its Bus commit.
    pub(in crate::engine) fail_after_commit: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next retirement waiter between its advance and its wait.
    pub(in crate::engine) before_wait: Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Shutdown found a pass running and now waits for its acknowledgement.
    pub(in crate::engine) awaiting_ack: tokio::sync::Notify,
    /// Unwind every pass at its start while set, counting each unwind (at
    /// most 64, so a respawning runner shows without flooding the log).
    pub(in crate::engine) unwind_every: std::sync::atomic::AtomicBool,
    pub(in crate::engine) unwinds: std::sync::atomic::AtomicUsize,
    /// Record the next kick that lands while a pass runs.
    pub(in crate::engine) kicked_running: Mutex<Option<mpsc::Sender<()>>>,
    /// Record that the next restore a pass scheduled waits for the runner.
    pub(in crate::engine) restore_waits: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next pass right after it handed the runner on (`end_pass`).
    pub(in crate::engine) after_handoff: Mutex<Option<Hold>>,
    /// Record that the next job whose pass left the runner has exited.
    pub(in crate::engine) pass_exit: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next slot completion after its result is stored, before its kick.
    pub(in crate::engine) before_completion_kick: Mutex<Option<Hold>>,
    /// Record the next quiet wait that only an owed completion kick holds.
    pub(in crate::engine) quiet_held: Mutex<Option<mpsc::Sender<()>>>,
    /// Record the next quiet check that decided to wait, whatever held it.
    pub(in crate::engine) quiet_waiting: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next quiet check between its two reads.
    pub(in crate::engine) between_quiet_reads:
        Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Park the next restore a pass scheduled just before its quiet wait.
    pub(in crate::engine) before_quiet: Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Park the next runner job before it takes the runner (its start CAS).
    pub(in crate::engine) job_start: Mutex<Option<Hold>>,
    /// Record the next slot completion whose kick has landed and count dropped.
    pub(in crate::engine) completion_settled: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next targeted Stop just before its accepting section.
    pub(in crate::engine) before_accept: Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// The deadline the last targeted Stop stamped.
    pub(in crate::engine) stop_deadline: Mutex<Option<tokio::time::Instant>>,
    /// Park the next launch after its post-PLAYING cancel check.
    pub(in crate::engine) after_playing: Mutex<Option<super::super::lifecycle_jobs::TestBarrier>>,
    /// Record that the next authority snapshot read entered. It never parks: it
    /// runs on an IPC worker.
    pub(in crate::engine) authority_read: Mutex<Option<mpsc::Sender<()>>>,
    /// Park the next authority snapshot read after its first epoch check.
    pub(in crate::engine) after_epoch_check: Mutex<Option<Hold>>,
    /// Record the next authority publication made with a change in flight: a
    /// claim's own publication, before the change waits for lifecycle.
    pub(in crate::engine) claim_published: Mutex<Option<mpsc::Sender<()>>>,
}

/// Parks through `block_in_place`: a Tokio worker hands its core to another
/// thread, a blocking-pool or plain thread just blocks, and a current-thread
/// runtime panics, so a flavor change fails loudly instead of stalling I/O.
pub(in crate::engine) fn park(hold: Option<Hold>) {
    if let Some((entered, resume)) = hold {
        tokio::task::block_in_place(|| {
            entered.send(()).expect("seam observer");
            resume.recv().expect("resume pass");
        });
    }
}

impl Seams {
    pub(in crate::engine) fn authority_read(&self) {
        let entered = self.authority_read.lock().take();
        if let Some(entered) = entered {
            let _ = entered.send(());
        }
    }

    pub(in crate::engine) fn claim_published(&self) {
        let claimed = self.claim_published.lock().take();
        if let Some(claimed) = claimed {
            let _ = claimed.send(());
        }
    }

    pub(in crate::engine) fn after_epoch_check(&self) {
        let hold = self.after_epoch_check.lock().take();
        park(hold);
    }

    pub(super) fn pass_start(&self) {
        let hold = self.pass_start.lock().take();
        park(hold);
        let unwind = self.unwind_pass.lock().take();
        if let Some(unwound) = unwind {
            unwound.send(()).expect("unwind observer");
            panic!("injected unwind at a pass start");
        }
        if self.unwind_every.load(std::sync::atomic::Ordering::SeqCst)
            && self.unwinds.load(std::sync::atomic::Ordering::SeqCst) < 64
        {
            self.unwinds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("injected unwind at every pass start");
        }
    }

    pub(in crate::engine) async fn before_admission(&self) {
        let barrier = self.before_admission.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("admission observer");
            resume.await.expect("resume admission");
        }
    }

    pub(in crate::engine) async fn before_accept(&self) {
        let barrier = self.before_accept.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("acceptance observer");
            resume.await.expect("resume acceptance");
        }
    }

    pub(in crate::engine) async fn after_playing(&self) {
        let barrier = self.after_playing.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("playing observer");
            resume.await.expect("resume after playing");
        }
    }

    pub(in crate::engine) fn before_reload_reply(&self, vacant: impl FnOnce() -> bool) {
        let record = self.before_reload_reply.lock().take();
        if let Some(record) = record {
            let _ = record.send(vacant());
        }
    }

    pub(in crate::engine) fn before_claim(&self) {
        let fail = self.fail_before_claim.lock().take();
        if let Some(failing) = fail {
            failing.send(()).expect("claim observer");
            panic!("injected unwind before the end's claim");
        }
    }

    pub(super) fn holding_step0(&self) {
        let took = self.holding_step0.lock().take();
        if let Some(took) = took {
            let _ = took.send(());
        }
    }

    pub(super) fn after_step0(&self) {
        let hold = self.after_step0.lock().take();
        park(hold);
    }

    /// Runs inside an unwind: never panics (a blocking-pool thread).
    pub(super) fn before_requeue(&self) {
        let hold = self.before_requeue.lock().take();
        if let Some((entered, resume)) = hold {
            tokio::task::block_in_place(|| {
                let _ = entered.send(());
                let _ = resume.recv();
            });
        }
    }

    pub(in crate::engine) fn tick_holding(&self) {
        let hold = self.tick_holding.lock().take();
        park(hold);
    }

    pub(in crate::engine) async fn terminal_handoff(&self) {
        let barrier = self.terminal_handoff.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("handoff observer");
            resume.await.expect("resume handoff");
        }
    }

    /// Runs on a Tokio worker; `park` hands its core off.
    pub(in crate::engine) fn failed_start_between(&self) {
        let hold = self.failed_start_between.lock().take();
        park(hold);
    }

    pub(super) fn after_handoff(&self) {
        let hold = self.after_handoff.lock().take();
        park(hold);
    }

    pub(super) fn pass_exit(&self) {
        let exited = self.pass_exit.lock().take();
        if let Some(exited) = exited {
            let _ = exited.send(());
        }
    }

    pub(super) fn before_completion_kick(&self) {
        let hold = self.before_completion_kick.lock().take();
        park(hold);
    }

    pub(super) fn quiet_held(&self) {
        let held = self.quiet_held.lock().take();
        if let Some(held) = held {
            let _ = held.send(());
        }
    }

    pub(super) fn quiet_waiting(&self) {
        let waiting = self.quiet_waiting.lock().take();
        if let Some(waiting) = waiting {
            let _ = waiting.send(());
        }
    }

    pub(super) async fn between_quiet_reads(&self) {
        let barrier = self.between_quiet_reads.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("quiet observer");
            resume.await.expect("resume quiet");
        }
    }

    /// Runs on a blocking-pool thread; `park` blocks it.
    pub(super) fn job_start(&self) {
        let hold = self.job_start.lock().take();
        park(hold);
    }

    pub(super) fn completion_settled(&self) {
        let settled = self.completion_settled.lock().take();
        if let Some(settled) = settled {
            let _ = settled.send(());
        }
    }

    pub(super) fn after_snapshot(&self, target: Option<&StartAttemptId>) {
        let hold = self
            .after_snapshot
            .lock()
            .take_if(|(armed, _)| armed.as_ref() == target)
            .map(|(_, hold)| hold);
        park(hold);
    }
}
