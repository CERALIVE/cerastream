//! A removed device can outlive its stream. Unknown work still belongs to the
//! retirement slot, including a mixer job that has not registered its close.
use super::*;
use cerastream_core::{config::AudioBackend, sources::AlsaPcmSpec};

#[derive(Debug)]
pub(super) struct Microphone {
    backend: AudioBackend,
    selection: AlsaPcmSpec,
    target: String,
}

impl Retained {
    pub(super) fn device(&self) -> bool {
        !self.cameras.is_empty() || self.microphone.is_some()
    }
}

impl CaptureRelease {
    pub(in crate::engine) fn hand_back(&self) -> bool {
        self.wait_jobs();
        self.release_except(true)
    }

    pub(super) fn is_device(&self, element: &gst::Element) -> bool {
        self.elements
            .lock()
            .iter()
            .any(|held| held.element == *element && held.device())
    }

    pub(super) fn record_panic(&self, job: &Pending) {
        let mut held = self.elements.lock();
        if let Some(device) = held
            .iter_mut()
            .find(|h| Some(&h.element) == job.element.as_ref() && h.device())
        {
            device.panicked = true;
        } else {
            self.quarantined.store(true, Ordering::Release);
        }
    }

    pub(super) fn running(&self, element: &gst::Element) -> bool {
        self.pending.lock().iter().any(|job| {
            job.element.as_ref() == Some(element)
                && job
                    .worker
                    .as_ref()
                    .is_some_and(|worker| !worker.done.is_set())
        })
    }

    /// A verified build owns all its probes. Only the shared owner can
    /// outlive the stream that detached a device.
    pub(in crate::engine) fn unrelated_free(&self) -> bool {
        self.can_open()
            || (self.build_deadline().is_none()
                && !self.quarantined.load(Ordering::Acquire)
                && self
                    .pending
                    .lock()
                    .iter()
                    .all(|job| job.element.as_ref().is_some_and(|e| self.is_device(e))))
    }

    /// Move only the removed reader's outstanding close. Its root owns the
    /// retained READY leaf, and NULL verification checks the entire subtree.
    pub(in crate::engine) fn detach_mic(
        &self,
        root: &gst::Element,
        device: &crate::engine::audio::ResolvedAudioDevice,
    ) {
        let Some(kept) = &device.safety.kept else {
            return;
        };
        let mut pending = self.pending.lock();
        if let Some(index) = pending
            .iter()
            .position(|job| job.element.as_ref() == Some(root))
        {
            kept.remember_mic(root, device.backend(), device.selection(), device.target());
            self.forget_closed(root);
            kept.pending.lock().push(pending.swap_remove(index));
        }
    }

    pub(in crate::engine) fn remember_mic(
        &self,
        element: &gst::Element,
        backend: AudioBackend,
        selection: &str,
        target: &str,
    ) {
        self.retain(element);
        if let Some(held) = self
            .elements
            .lock()
            .iter_mut()
            .find(|h| h.element == *element)
        {
            held.microphone = Some(Microphone {
                backend,
                selection: AlsaPcmSpec::classify(selection),
                target: target.to_owned(),
            });
        }
    }

    pub(in crate::engine) fn mic_busy(
        &self,
        backend: AudioBackend,
        selection: &str,
        target: &str,
    ) -> bool {
        let key = AlsaPcmSpec::classify(selection);
        self.elements.lock().iter().any(|held| {
            held.microphone.as_ref().is_some_and(|mic| {
                mic.selection.same_endpoint(&key)
                    || (mic.backend == backend && mic.target == target)
            })
        })
    }

    pub(in crate::engine) fn device_pending(&self) -> bool {
        self.elements.lock().iter().any(Retained::device)
    }

    pub(in crate::engine) fn camera_pending(&self) -> bool {
        self.elements
            .lock()
            .iter()
            .any(|held| !held.cameras.is_empty())
    }

    pub(in crate::engine) fn camera_limit(&self) -> bool {
        let held = self.elements.lock();
        let mut cameras = std::collections::BTreeSet::new();
        for h in held.iter().filter(|h| !h.cameras.is_empty()) {
            cameras.insert(h.identity.as_ref().unwrap_or(&h.cameras[0]));
        }
        cameras.len() >= 3
    }

    pub(in crate::engine) fn overdue(&self, now: Instant) -> bool {
        let mut overdue = false;
        for held in self.elements.lock().iter_mut().filter(|h| h.device()) {
            if now.saturating_duration_since(held.since)
                >= crate::engine::retirement::NATIVE_RETIREMENT_LIMIT
            {
                overdue = true;
                if !std::mem::replace(&mut held.logged, true) {
                    let id = held
                        .microphone
                        .as_ref()
                        .map_or_else(|| held.cameras[0].as_str(), |mic| mic.selection.device());
                    cerastream_core::jlog!(
                        Warning,
                        "device release overdue: {id} at NULL ({})",
                        held.name
                    );
                }
            }
        }
        overdue
    }

    pub(in crate::engine) fn recovering(&self) -> bool {
        self.recovering.load(Ordering::Acquire)
    }

    pub(in crate::engine) fn reset_idle(&self) {
        *self.overdue_idle.lock() = None;
    }

    /// The grace starts at idle, even if the close has been stuck for hours.
    /// Both this decision and Start admission are made under Inner.
    pub(in crate::engine) fn withhold(&self, now: Instant, idle: bool) -> bool {
        if !self.overdue(now) || !idle {
            self.reset_idle();
            return false;
        }
        let since = *self.overdue_idle.lock().get_or_insert(now);
        if now.saturating_duration_since(since) < Duration::from_secs(60) {
            return false;
        }
        self.recovering.store(true, Ordering::Release);
        true
    }

    pub(in crate::engine) fn ping_sent(&self) {
        self.recovering.store(false, Ordering::Release);
    }
}
