//! What the single preference does while its microphone is missing (ADR-0007 §11): it
//! meters nothing. A client that no longer lists the picked card cannot tell whose level
//! it is sent, so another microphone's would be shown as the picked one's.

use std::time::Instant;

use cerastream_core::config::AudioBackend;
use cerastream_ipc::events::{Event, MeterUnavailableReason};

use crate::engine::meter_select::MeterTarget;

use super::demotion::SILENT_PROBE_WINDOW;
use super::{AudioMeter, SidecarFactory};

/// A PipeWire target that refused or ended its stream while a pick was set and it was still
/// listed: the list is a moment behind a pull, and an opaque pick counts as listed forever.
pub(super) struct Refused {
    target: String,
    retry_at: Instant,
}

impl<F: SidecarFactory> AudioMeter<F> {
    pub(super) fn note_refused(&mut self, target: String, now: Instant) {
        if self.backend == AudioBackend::Pipewire && self.preferred.is_some() {
            self.refused = Some(Refused {
                target,
                retry_at: now + SILENT_PROBE_WINDOW,
            });
        }
    }

    /// A target that left the list opens at once when it is back.
    pub(super) fn forget_unlisted_refusal(&mut self, candidates: &[MeterTarget]) {
        self.refused.take_if(|refused| {
            !candidates
                .iter()
                .any(|candidate| candidate.capture_target == refused.target)
        });
    }

    pub(super) fn awaits_retry(&self, target: &MeterTarget, now: Instant) -> bool {
        self.refused.as_ref().is_some_and(|refused| {
            refused.target == target.capture_target && now < refused.retry_at
        })
    }

    /// With no sidecar left to say so, report the missing microphone once and keep that
    /// for hydration: the last level sent may be another microphone's.
    pub(super) fn report_missing(&mut self, listed: bool) -> Option<Event> {
        if (listed && self.refused.is_none())
            || self.live.is_some()
            || self.targets.is_active()
            || self.barrier().is_some()
            || self.ended.is_some()
        {
            return None;
        }
        self.ended = Some(Event::audio_level_unavailable(
            MeterUnavailableReason::NoDevice,
        ));
        self.ended.clone()
    }
}
