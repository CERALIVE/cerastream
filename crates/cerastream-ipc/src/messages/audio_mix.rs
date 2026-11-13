//! Additive audio-mix wire types. Runtime support is negotiated separately.
use serde::{Deserialize, Serialize};

/// One configured input; `embedded` reserves audio inside the selected network source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioInputConfig {
    pub input_id: String,
    /// Track numbers (1 through 4 when mixing is supported).
    pub tracks: Vec<u8>,
    /// Gain in dB, distinct from measured dBFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    /// Per-input delay in unsigned milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
}

/// Live values to change for one input, preserving omitted values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMixUpdate {
    pub input_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
}

/// Fully applied gain (dB), mute and delay (milliseconds) for one input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMixState {
    pub input_id: String,
    pub gain_db: f64,
    pub mute: bool,
    pub delay_ms: u32,
}

/// `set-audio-mix` params; input/track membership is a start-time configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAudioMixParams {
    pub inputs: Vec<AudioMixUpdate>,
}

/// `set-audio-mix` applied state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAudioMixResult {
    pub inputs: Vec<AudioMixState>,
}

/// Optional audio-mix capability bounds; absent until the engine supports mixing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMixCaps {
    pub max_inputs: u8,
    pub max_tracks: u8,
    pub gain_db_min: f64,
    pub gain_db_max: f64,
    pub delay_ms_max: u32,
}
