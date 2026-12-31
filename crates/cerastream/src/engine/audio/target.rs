//! Backend target resolution. Only ordinary capture can follow roster updates.

use std::sync::Arc;

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::error::EngineError;
use cerastream_transport::ReconnectCancel;

use super::super::capture_resilience::StartOrigin;
use super::super::mic_routes::CaptureRelease;
use super::audio_device_unavailable;

/// One persisted selection resolved onto the backend target used for this open.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedAudioDevice {
    backend: AudioBackend,
    selection: String,
    target: AudioTarget,
    pub(in crate::engine) safety: AudioSafety,
}

/// Shared by probes, capture branches and live mixer rebinds of a graph.
#[derive(Debug, Clone, Default)]
pub(in crate::engine) struct AudioSafety {
    pub(in crate::engine) cancel: Option<Arc<ReconnectCancel>>,
    pub(in crate::engine) kept: Option<Arc<CaptureRelease>>,
}

impl AudioSafety {
    pub(in crate::engine) fn admit_device(
        &self,
        backend: AudioBackend,
        selection: &str,
        target: &str,
    ) -> Result<(), EngineError> {
        self.admit()?;
        if !self.available(backend, selection, target) {
            return Err(audio_device_unavailable(backend, selection));
        }
        Ok(())
    }

    pub(in crate::engine) fn admit(&self) -> Result<(), EngineError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.check().is_err())
        {
            return Err(EngineError::StartCancelled);
        }
        Ok(())
    }

    pub(in crate::engine) fn available(
        &self,
        backend: AudioBackend,
        selection: &str,
        target: &str,
    ) -> bool {
        self.kept
            .as_ref()
            .is_none_or(|kept| kept.unrelated_free() && !kept.mic_busy(backend, selection, target))
    }

    /// Whether silence may stand in for a microphone that does not open: never on an
    /// operator's launch, nor while a failed open has yet to close.
    pub(in crate::engine) fn allows_silence(
        &self,
        origin: StartOrigin,
        backend: AudioBackend,
        device: &str,
    ) -> bool {
        origin == StartOrigin::Internal && self.available(backend, device, device)
    }

    pub(in crate::engine) fn close(&self, element: &gstreamer::Element) -> bool {
        if super::super::mic_routes::request_null(element) {
            return true;
        }
        if let Some(kept) = &self.kept {
            kept.retain_unconfirmed_close(element);
        }
        false
    }
}

#[derive(Debug, Clone)]
enum AudioTarget {
    Roster(String),
    Verified {
        target: String,
        node_name: Option<String>,
        release: Arc<CaptureRelease>,
    },
}

impl ResolvedAudioDevice {
    pub(crate) fn new(backend: AudioBackend, selection: &str, target: &str) -> Self {
        Self {
            backend,
            selection: selection.to_string(),
            target: AudioTarget::Roster(target.to_string()),
            safety: AudioSafety::default(),
        }
    }

    pub(in crate::engine) fn verified(
        backend: AudioBackend,
        selection: &str,
        target: String,
        node_name: Option<String>,
        release: Arc<CaptureRelease>,
    ) -> Self {
        Self {
            backend,
            selection: selection.to_string(),
            target: AudioTarget::Verified {
                target,
                node_name,
                release,
            },
            safety: AudioSafety::default(),
        }
    }

    pub(in crate::engine) fn with_safety(mut self, safety: AudioSafety) -> Self {
        self.safety = safety;
        self
    }

    pub(in crate::engine) fn backend(&self) -> AudioBackend {
        self.backend
    }

    pub(crate) fn selection(&self) -> &str {
        &self.selection
    }

    pub(crate) fn target(&self) -> &str {
        match &self.target {
            AudioTarget::Roster(target) | AudioTarget::Verified { target, .. } => target,
        }
    }

    pub(super) fn release(&self) -> Option<&CaptureRelease> {
        match &self.target {
            AudioTarget::Roster(_) => None,
            AudioTarget::Verified { release, .. } => Some(release),
        }
    }

    pub(in crate::engine) fn roster_is_current(
        &self,
        registry: &std::sync::Mutex<DeviceRegistry>,
    ) -> bool {
        self.backend != AudioBackend::Pipewire
            || registry
                .try_lock()
                .is_ok_and(|roster| self.roster_agrees(&roster))
    }

    pub(super) fn refresh_roster_target(&mut self, registry: &DeviceRegistry) -> Option<&str> {
        let AudioTarget::Roster(current) = &mut self.target else {
            return None;
        };
        let target = registry.pipewire_target(&self.selection)?;
        if target == *current {
            return None;
        }
        *current = target;
        Some(current.as_str())
    }

    pub(super) fn roster_agrees(&self, registry: &DeviceRegistry) -> bool {
        let AudioTarget::Verified {
            target,
            node_name: Some(name),
            ..
        } = &self.target
        else {
            return true;
        };
        let selected = registry.pipewire_target(&self.selection);
        registry.list().into_iter().all(|row| {
            row.pipewire_node.as_ref().is_none_or(|node| {
                let maps_selection = row.id == self.selection
                    || selected
                        .as_deref()
                        .is_some_and(|key| node.target_object() == Some(key));
                !maps_selection
                    || (node.node_name.as_ref() == Some(name)
                        && node.object_serial.as_ref() == Some(target))
            })
        })
    }
}

/// Resolve the unchanged config selection to the backend's live capture target.
///
/// PipeWire must find the named card in the registry; an unknown explicit card is
/// a typed failure and never falls through to another enumerated microphone.
pub(crate) fn resolve_audio_device(
    backend: AudioBackend,
    selection: &str,
    registry: &DeviceRegistry,
) -> Result<ResolvedAudioDevice, EngineError> {
    let target = match backend {
        AudioBackend::Alsa => selection.to_string(),
        AudioBackend::Pipewire => registry
            .pipewire_target(selection)
            .ok_or_else(|| audio_device_unavailable(backend, selection))?,
    };
    Ok(ResolvedAudioDevice::new(backend, selection, &target))
}
