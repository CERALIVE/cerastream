//! Session capture health and internal failover observability on `status.active_encode`.

use serde::{Deserialize, Serialize};

use crate::error::CaptureCause;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureStatus {
    pub state: CaptureState,
    pub live_inputs: Vec<String>,
    pub degraded_inputs: Vec<DegradedInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby_since_ms: Option<u64>,
    /// On standby for a network input only: whether it comes back by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_auto_resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<CaptureSuspension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<CaptureTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_source: Option<ActiveSourceMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retime: Option<RetimeCounters>,
    pub failover_rate_policy: FailoverRatePolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Normal,
    Degraded,
    Standby,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedInput {
    pub input_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<CaptureCause>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSuspension {
    pub kind: SuspensionKind,
    pub since_ms: u64,
    pub resume_attempts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspensionKind {
    CompositionPrimaryAbsent,
    PassthroughSourceAbsent,
    RateAdapted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTransition {
    pub kind: TransitionKind,
    pub since_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Suspend,
    Resume,
    Adapt,
    Restore,
    SafeHarbor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveSourceMode {
    pub input_id: String,
    pub width: u32,
    pub height: u32,
    pub framerate: f64,
    pub retimed: bool,
    pub rescaled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetimeCounters {
    #[serde(rename = "in")]
    pub input: u64,
    #[serde(rename = "out")]
    pub output: u64,
    #[serde(rename = "drop")]
    pub dropped: u64,
    #[serde(rename = "duplicate")]
    pub duplicated: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverRatePolicy {
    #[default]
    Retime,
    Adapt,
}
