//! Current-session switch targets, distinct from capture discovery and build capabilities.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionSwitchTargetKind {
    Capture,
    Synthetic,
    Network,
}

/// An already-built leg addressable by `switch-input.input_id` in this session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSwitchTarget {
    pub input_id: String,
    pub kind: SessionSwitchTargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_framerate: Option<f64>,
}

/// A fresh snapshot, not a reservation. Empty while idle or without a program switch.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ListSwitchTargetsResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_input: Option<String>,
    pub switch_targets: Vec<SessionSwitchTarget>,
}
