//! `switch-audio` (additive; the audio mirror of switch-input).
use serde::{Deserialize, Serialize};

use super::InputMode;
#[cfg(doc)]
use super::SwitchInputParams;

/// `switch-audio` params (`switchAudioParamsSchema`). The audio analogue of
/// [`SwitchInputParams`]: it drives the live audio `fallbackswitch` `active-pad`
/// (the Task-17 `AudioSwitchGraph`), never the video switch. `mode` is optional
/// (absent ⇒ manual); an unknown `audio_input_id` is rejected with the audio-
/// specific not-found error, never the video `device.not_found`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchAudioParams {
    /// Audio device/input identifier from `list-devices`.
    pub audio_input_id: String,
    /// Switch mode; absent ⇒ manual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<InputMode>,
    /// Additive (0.27.0): the running mix leg to re-bind to `audio_input_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

/// `switch-audio` result (`switchAudioResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchAudioResult {
    /// The audio input id now active.
    pub active_audio_input: String,
    /// The mode now in effect.
    pub mode: InputMode,
    /// Additive (0.27.0): the device a re-bound leg now captures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_device: Option<String>,
}
