//! The Apply verdict: the one outcome a `change-config` ends with, kept in the
//! Stop ledger so an accepted Stop and the Apply decide it in the same `inner`
//! sections.
//!
//! A Stop accepted on the change's own stream decides `stopped` in its acceptance
//! section when it cuts into the change's path (any cause, owner decision R2),
//! and that section also announces it and projects Stopping: one cut, never a
//! ledger-only accept. [`ChangeSlot::reserve_install`] is the Apply's
//! one irrevocable point. Every method runs under `inner`, and its caller
//! performs the effect it allows (publish, install) in the same hold.
use cerastream_ipc::messages::ConfigChangePhase;
use cerastream_ipc::start_attempt::StartAttemptId;

use super::receipt::Receipts;
use crate::engine::authority::CutIn;
use crate::engine::stop_ledger::Found;

/// A change whose own work unwound before it was decided ends with this reason.
pub(in crate::engine) const REASON_INTERNAL_ERROR: &str = "internal_error";

/// How a change ended: the phase and reason its RPC and its event both carry.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::engine) struct Terminal {
    pub(in crate::engine) locked_size: Option<String>,
    pub(in crate::engine) phase: ConfigChangePhase,
    pub(in crate::engine) reason: Option<String>,
}

impl Terminal {
    /// An accepted Stop won the change.
    pub(in crate::engine) fn stopped() -> Self {
        Self {
            locked_size: None,
            phase: ConfigChangePhase::RollbackFailed,
            reason: Some("stopped".into()),
        }
    }

    pub(in crate::engine) fn internal_error() -> Self {
        Self {
            locked_size: None,
            phase: ConfigChangePhase::RollbackFailed,
            reason: Some(REASON_INTERNAL_ERROR.into()),
        }
    }
}

#[derive(Debug)]
enum State {
    Admitted,
    /// Final, with nothing to install.
    Decided(Terminal),
    /// Final, and its in-memory install ran.
    Installed(Terminal),
    /// Final, and its terminal event went out.
    Announced(Terminal),
}

impl State {
    const fn terminal(&self) -> Option<&Terminal> {
        match self {
            Self::Admitted => None,
            Self::Decided(terminal) | Self::Installed(terminal) | Self::Announced(terminal) => {
                Some(terminal)
            }
        }
    }
}

struct ChangeVerdict {
    attempt: String,
    /// The stream current at admission: only a Stop on this exact identity
    /// decides `stopped`, even when the request named no stream.
    stream: Option<StartAttemptId>,
    /// The path a Stop cuts into, fixed at admission: `Apply`, or `Layout` for a
    /// layout-only change.
    path: CutIn,
    /// `applying` went out, so exactly one terminal event is owed.
    applying: bool,
    state: State,
}

/// The ledger's one in-flight Apply verdict, and the receipts kept for changes
/// that asked for one.
#[derive(Default)]
pub(in crate::engine) struct ChangeSlot {
    verdict: Option<ChangeVerdict>,
    /// Each takes its verdict's terminal in the section that decides it, and
    /// outlives the verdict, its claim and its stream.
    pub(in crate::engine) receipts: Receipts,
}

impl ChangeSlot {
    fn of(&mut self, attempt: &str) -> Option<&mut ChangeVerdict> {
        self.verdict
            .as_mut()
            .filter(|verdict| verdict.attempt == attempt)
    }

    /// The verdict just went final in this section: its receipt takes it.
    fn keep_final(&mut self) {
        if let Some(verdict) = &self.verdict {
            if let (Some(stream), Some(terminal)) = (&verdict.stream, verdict.state.terminal()) {
                self.receipts.settle(stream, &verdict.attempt, terminal);
            }
        }
    }

    /// Admission, in the section that claims the change: refused while another
    /// change's verdict is still held. A change that keeps a receipt, checked by
    /// [`Receipts::admission`] in that section, reserves it with its stream.
    pub(in crate::engine) fn admit(
        &mut self,
        attempt: &str,
        stream: Option<StartAttemptId>,
        path: CutIn,
        receipt: bool,
    ) -> bool {
        if self.verdict.is_some() {
            return false;
        }
        if let Some(stream) = stream.as_ref().filter(|_| receipt) {
            self.receipts.reserve(stream, attempt);
        }
        self.verdict = Some(ChangeVerdict {
            attempt: attempt.to_owned(),
            stream,
            path,
            applying: false,
            state: State::Admitted,
        });
        true
    }

    /// Admitted and not yet decided: the change may still act.
    pub(in crate::engine) fn is_open(&self, attempt: &str) -> bool {
        self.verdict.as_ref().is_some_and(|verdict| {
            verdict.attempt == attempt && matches!(verdict.state, State::Admitted)
        })
    }

    /// The final outcome, once decided.
    pub(in crate::engine) fn settled(&self, attempt: &str) -> Option<Terminal> {
        self.verdict
            .as_ref()
            .filter(|verdict| verdict.attempt == attempt)
            .and_then(|verdict| verdict.state.terminal().cloned())
    }

    /// `applying` goes out only while the verdict is undecided; the caller
    /// publishes it in this hold. A refusal publishes nothing.
    pub(in crate::engine) fn mark_applying(&mut self, attempt: &str) -> bool {
        match self.of(attempt) {
            Some(verdict) if matches!(verdict.state, State::Admitted) => {
                verdict.applying = true;
                true
            }
            _ => false,
        }
    }

    /// The acceptance hook, in the accepting section right after
    /// `StopLedger::accept`: a Stop held on the change's own stream decides
    /// `stopped` when that record cuts into the path fixed at admission (the
    /// one rule, `StopRecord::cuts_in`). Returns whether it decided; the caller
    /// announces it in the same section, before the section's projection.
    pub(in crate::engine) fn stop_accepted(&mut self, found: &Found) -> bool {
        let Found::Held { record, .. } = found else {
            return false;
        };
        self.stop_on(&record.id, |path| record.cuts_in(path))
    }

    /// A legacy Stop is taking this exact stream out of service. It does not
    /// grant targeted Stop's separate media or runner cut-in rights.
    pub(in crate::engine) fn legacy_stop_retiring(&mut self, stream: &StartAttemptId) -> bool {
        self.stop_on(stream, |_| true)
    }

    fn stop_on(&mut self, stream: &StartAttemptId, cuts_in: impl FnOnce(CutIn) -> bool) -> bool {
        match self.verdict.as_mut() {
            Some(verdict)
                if matches!(verdict.state, State::Admitted)
                    && verdict.stream.as_ref() == Some(stream)
                    && cuts_in(verdict.path) =>
            {
                verdict.state = State::Decided(Terminal::stopped());
                self.keep_final();
                true
            }
            _ => false,
        }
    }

    /// The irrevocable point, after all fallible staging: an undecided verdict
    /// becomes `terminal`, installed, and the caller runs its infallible swaps
    /// in this hold. A decided verdict refuses with its own outcome, and nothing
    /// is written.
    pub(in crate::engine) fn reserve_install(
        &mut self,
        attempt: &str,
        terminal: Terminal,
    ) -> Result<(), Terminal> {
        let Some(verdict) = self.of(attempt) else {
            return Err(Terminal::internal_error());
        };
        match verdict.state {
            State::Admitted => {
                verdict.state = State::Installed(terminal);
                self.keep_final();
                Ok(())
            }
            State::Decided(ref decided)
            | State::Installed(ref decided)
            | State::Announced(ref decided) => Err(decided.clone()),
        }
    }

    /// A final outcome with nothing to install. A verdict already final keeps
    /// its own outcome, which is returned.
    pub(in crate::engine) fn decide(&mut self, attempt: &str, terminal: Terminal) -> Terminal {
        let Some(verdict) = self.of(attempt) else {
            return Terminal::internal_error();
        };
        if let Some(decided) = verdict.state.terminal() {
            return decided.clone();
        }
        verdict.state = State::Decided(terminal.clone());
        self.keep_final();
        terminal
    }

    /// The terminal owed and not yet announced. The one announcing section
    /// publishes it, then calls [`Self::mark_announced`]: a publish that
    /// unwinds leaves it owed, and nothing is ever sent twice.
    pub(in crate::engine) fn owed(&self) -> Option<(String, Terminal)> {
        let verdict = self.verdict.as_ref().filter(|verdict| verdict.applying)?;
        match &verdict.state {
            State::Decided(terminal) | State::Installed(terminal) => {
                Some((verdict.attempt.clone(), terminal.clone()))
            }
            State::Admitted | State::Announced(_) => None,
        }
    }

    pub(in crate::engine) fn mark_announced(&mut self) {
        let owed = self.owed().map(|(_, terminal)| terminal);
        if let (Some(terminal), Some(verdict)) = (owed, self.verdict.as_mut()) {
            verdict.state = State::Announced(terminal);
        }
    }

    /// The last holder of the change's claim is gone: the verdict goes, and the
    /// terminal it still owes is returned for the caller to publish in this
    /// hold. An undecided change that published `applying` owes
    /// `internal_error`, and its receipt keeps it; one that did not keeps none.
    pub(in crate::engine) fn release(&mut self, attempt: &str) -> Option<Terminal> {
        let verdict = self.verdict.take_if(|verdict| verdict.attempt == attempt)?;
        let undecided = matches!(verdict.state, State::Admitted);
        let owed = match verdict.state {
            _ if !verdict.applying => None,
            State::Admitted => Some(Terminal::internal_error()),
            State::Decided(terminal) | State::Installed(terminal) => Some(terminal),
            State::Announced(_) => None,
        };
        if let Some(stream) = verdict.stream.as_ref().filter(|_| undecided) {
            match &owed {
                Some(terminal) => self.receipts.settle(stream, attempt, terminal),
                None => self.receipts.forget_undecided(stream, attempt),
            }
        }
        owed
    }
}

#[cfg(test)]
#[path = "../tests/stop_verdict.rs"]
mod tests;
