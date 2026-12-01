use std::collections::VecDeque;

use cerastream_ipc::events::StopOutcome;
use cerastream_ipc::start_attempt::StartAttemptId;
use cerastream_ipc::stop_settlement::{StopSettlementOutcome, StopSettlementResult};

use super::Inner;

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
    pub(super) fn stop_settlement(&self, attempt_id: StartAttemptId) -> StopSettlementResult {
        let outcome = if self
            .attempt_owner
            .as_ref()
            .is_some_and(|owner| owner.id == attempt_id)
        {
            StopSettlementOutcome::Held
        } else if let Some(retiring) = self.retiring.as_ref().filter(|retiring| {
            retiring
                .attempt_owner()
                .is_some_and(|owner| owner.id == attempt_id)
        }) {
            retiring.stop_settlement_outcome()
        } else {
            self.recent_settlements.outcome(&attempt_id)
        };
        StopSettlementResult {
            attempt_id,
            outcome,
            state: self.state,
            held: self.start_fenced(),
        }
    }
}
