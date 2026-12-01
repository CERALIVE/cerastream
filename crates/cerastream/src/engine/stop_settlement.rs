use std::collections::VecDeque;

use cerastream_ipc::events::StopOutcome;
use cerastream_ipc::start_attempt::StartAttemptId;
use cerastream_ipc::stop_settlement::{StopSettlementOutcome, StopSettlementResult};

use super::{Engine, Inner};

const CAPACITY: usize = 16;

#[derive(Default)]
pub(super) struct RecentSettlements(VecDeque<(StartAttemptId, StopOutcome)>);

impl RecentSettlements {
    pub(super) fn record(&mut self, id: StartAttemptId, outcome: StopOutcome) {
        if self.0.len() == CAPACITY {
            let _oldest = self.0.pop_front();
        }
        self.0.push_back((id, outcome));
    }

    fn outcome(&self, id: &StartAttemptId) -> StopSettlementOutcome {
        match self.0.iter().find(|(recorded, _)| recorded == id) {
            Some((_, StopOutcome::Released)) => StopSettlementOutcome::Released,
            Some((_, StopOutcome::Quarantined)) => StopSettlementOutcome::Quarantined,
            None => StopSettlementOutcome::Unknown,
        }
    }
}

impl Inner {
    fn settlement_outcome(&self, attempt_id: &StartAttemptId) -> StopSettlementOutcome {
        if self
            .attempt_owner
            .as_ref()
            .is_some_and(|owner| &owner.id == attempt_id)
        {
            StopSettlementOutcome::Held
        } else if let Some(retiring) = self.retiring.as_ref().filter(|retiring| {
            retiring
                .attempt_owner()
                .is_some_and(|owner| &owner.id == attempt_id)
        }) {
            retiring.stop_settlement_outcome()
        } else {
            self.recent_settlements.outcome(attempt_id)
        }
    }
}

impl Engine {
    pub(super) fn stop_settlement_snapshot(
        &self,
        attempt_id: StartAttemptId,
    ) -> StopSettlementResult {
        let inner = self.inner.lock();
        let outcome = inner.settlement_outcome(&attempt_id);
        let state = inner.state;
        #[cfg(test)]
        {
            let barrier = self.stop_settlement_snapshot_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                tokio::task::block_in_place(|| {
                    entered.send(()).unwrap();
                    resume.blocking_recv().unwrap();
                });
            }
        }
        StopSettlementResult {
            attempt_id,
            outcome,
            state,
            held: inner.start_fenced(),
        }
    }
}
