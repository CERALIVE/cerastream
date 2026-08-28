//! The `[audio]` config table.

use serde::{Deserialize, Serialize};

/// Capture backend used for physical and opaque program-audio selections.
///
/// ALSA remains the default and rollback path. PipeWire is opt-in until the
/// release-time default flip, and requires the `pipewiresrc` GStreamer factory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBackend {
    #[default]
    Alsa,
    Pipewire,
}

impl AudioBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alsa => "alsa",
            Self::Pipewire => "pipewire",
        }
    }
}

impl std::fmt::Display for AudioBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub backend: AudioBackend,
}

impl AudioConfig {
    /// Keep configs written before this key existed byte-stable while ALSA is the
    /// default. The later release flip changes only [`AudioBackend::default`].
    #[must_use]
    pub(super) fn is_default(&self) -> bool {
        self.backend == AudioBackend::default()
    }
}
