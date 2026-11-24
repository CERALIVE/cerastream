//! Additive (0.27.0) idle meter targets. Runtime support is negotiated separately.
use serde::{Deserialize, Serialize};

use super::AudioBackendWire;

/// One local input the idle meter reports under its own `input_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeterTarget {
    pub input_id: String,
    /// Capture device id.
    pub device: String,
    /// Overrides the engine's configured capture backend for this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<AudioBackendWire>,
}

/// `set-meter-targets` params: the complete idle target list, replacing the last.
/// The single `reload-config.audio.meter_device` preference keeps working.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMeterTargetsParams {
    pub targets: Vec<MeterTarget>,
}

/// `set-meter-targets` result: the targets now applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMeterTargetsResult {
    pub targets: Vec<MeterTarget>,
}
