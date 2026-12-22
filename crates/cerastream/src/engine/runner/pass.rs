//! One pass: step 0 decides, takes lifecycle and reaps under one `inner` hold;
//! step 2 runs the exit of the current identity, if one is owed.

use super::*;

impl crate::engine::Inner {
    /// What only the runner finalizes: an unwound publication, an end an accepted
    /// Stop is owed, a current identity quarantined in place, an identity-less slot.
    pub(super) fn runner_owned(&self) -> bool {
        self.stop_ledger.pending.is_some()
            || self.stop_owed()
            || self.exit_owed().is_some()
            || self
                .retiring
                .as_ref()
                .is_some_and(|slot| slot.ready_to_reap())
    }

    pub(super) fn pass_mark(&self) -> PassMark {
        PassMark {
            token: self.stop_ledger.token(),
            pending: self.stop_ledger.pending.is_some(),
            slot: self.retiring.as_ref().map(|slot| slot.progress()),
            identity: self.current_record().is_some(),
            state: self.state,
        }
    }
}

impl Engine {
    pub(super) fn stop_pass(&self, runner: &Runner) {
        if runner.closing() {
            return;
        }
        // Step 0: decide, take lifecycle, reap and name the current identity
        // whose exit is owed under one `inner` hold. A pass with work keeps lifecycle to
        // its end, so the exit below acts on this snapshot and no Start, end or
        // other reap lands in between. A restore this reap schedules therefore
        // runs without this pass retaking `inner`, unless it has an exit to run.
        let (lifecycle, target) = {
            let mut inner = self.inner.lock();
            *runner.mark.lock() = Some(inner.pass_mark());
            let lifecycle = inner
                .runner_owned()
                .then(|| self.lifecycle.try_lock_for_runner())
                .flatten();
            let target = lifecycle.as_ref().and_then(|_| {
                #[cfg(test)]
                runner.seams.holding_step0();
                self.reap_session_retirement(&mut inner);
                inner.exit_owed()
            });
            (lifecycle, target)
        };
        #[cfg(test)]
        runner.seams.after_step0();
        if runner.closing() {
            return;
        }
        let Some(_lifecycle) = lifecycle else {
            #[cfg(test)]
            runner.seams.after_snapshot(None);
            return;
        };
        // Step 1 was taken above; step 2: the target's exit and the reap.
        #[cfg(test)]
        runner
            .seams
            .after_snapshot(target.as_ref().map(|record| &record.id));
        if target.is_none() || runner.closing() {
            return;
        }
        self.retire_current_stream(crate::engine::lifecycle::RetireFor::TargetedStop);
        let mut inner = self.inner.lock();
        self.reap_session_retirement(&mut inner);
    }

    /// Close the runner before shutdown's own retirement; never start a pass.
    pub(in crate::engine) async fn close_runner(&self) {
        if !self.runner.close() {
            return;
        }
        let deadline = Instant::now() + self.change_deadlines.lock().teardown();
        #[cfg(test)]
        self.runner.seams.awaiting_ack.notify_waiters();
        if !self.runner.acknowledged(deadline).await {
            cerastream_core::jlog!(Warning, "stop pass abandoned at shutdown");
        }
    }
}
