//! Attempt-scoped, read-only Stop settlement.

use serde::{Deserialize, Serialize};

use crate::{messages::StreamState, start_attempt::StartAttemptId};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct StopSettlementParams {
    pub attempt_id: StartAttemptId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopSettlementOutcome {
    Held,
    Retiring,
    Released,
    Quarantined,
    Unknown,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct StopSettlementResult {
    pub attempt_id: StartAttemptId,
    pub outcome: StopSettlementOutcome,
    pub state: StreamState,
    pub held: bool,
}
