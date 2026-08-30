//! The `[audio]` config table.

use serde::{Deserialize, Serialize};

/// Capture backend used for physical and opaque program-audio selections.
///
/// PipeWire is the default as of the trixie release: the board drill proved
/// concurrent meter+program capture, HDMI-RX audio through `pipewiresrc`, A/V
/// sync inside the 80 ms bound, and USB hotplug recovery on real hardware. It
/// requires the `pipewiresrc` GStreamer factory, which the device image installs.
///
/// ALSA remains a fully supported value and the rollback hatch — an operator sets
/// `backend = "alsa"` and reboots to return to the single-handle lease path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBackend {
    Alsa,
    #[default]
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
    /// Keep a config that does not spell the key byte-stable on rewrite. This
    /// survives the default flip unchanged: an absent `[audio]` section still
    /// deserializes to the default and therefore still serializes to nothing. What
    /// the flip DOES change is which backend that silence means — such a config now
    /// runs PipeWire, which is the point of the release. An operator who wants the
    /// ALSA rollback must spell `backend = "alsa"`, and that value is non-default,
    /// so it is written out.
    #[must_use]
    pub(super) fn is_default(&self) -> bool {
        self.backend == AudioBackend::default()
    }
}
