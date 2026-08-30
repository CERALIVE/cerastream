//! Delivery-confirmation demotion (ADR-0007 §10): the judgement that a candidate
//! whose sidecar owns its capture source without ever producing a sample is not
//! metering, and the bounded re-arm that lets such a card back in.
//!
//! Split out of [`super`] alongside [`super::reservation`] so the coordinator keeps
//! only the lease/lifecycle behaviour. [`crate::engine::meter_select`] answers
//! "which cards, in what order"; this answers "which of them actually works".

use std::time::{Duration, Instant};

use cerastream_core::preview::{AudioMeterHost, MeterSidecar};

use crate::engine::meter_select::MeterTarget;

use super::{AudioMeter, SidecarFactory};

/// How long a candidate may own the sidecar source without delivering a single
/// sample before it is demoted. Generous enough for a slow USB card to start (the
/// sidecar's own open budget is 1500 ms) and short enough that an operator sees the
/// meter settle on a working card within a couple of seconds of boot or hotplug.
const SILENT_PROBE_WINDOW: Duration = Duration::from_secs(2);

/// How long the meter stays parked once EVERY candidate has been demoted, before it
/// re-probes them all. Bounds the open/close churn of a board whose only audio card
/// is switched off, while still picking that card up on its own once it is switched
/// on — no operator action, no restart.
const SILENT_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// The live meter for one selected device.
pub(super) struct Live<S: MeterSidecar> {
    pub(super) host: AudioMeterHost<S>,
    pub(super) device: String,
    pub(super) capture_target: String,
    /// When the sidecar most recently became the confirmed owner. Only time spent
    /// owning the handle counts toward [`SILENT_PROBE_WINDOW`] — time spent
    /// streaming or mid-handoff was never this device's chance to deliver a sample.
    pub(super) owning_since: Option<Instant>,
}

impl<S: MeterSidecar> Live<S> {
    pub(super) fn note_owner_window(&mut self, now: Instant) {
        if self.host.is_metering() {
            self.owning_since.get_or_insert(now);
        } else {
            self.owning_since = None;
        }
    }

    /// The card opened but was never triggered: it has held the handle for the whole
    /// probe window without ever delivering a sample.
    fn is_untriggered(&self, now: Instant) -> bool {
        !self.host.has_produced_level()
            && self
                .owning_since
                .is_some_and(|since| now.saturating_duration_since(since) >= SILENT_PROBE_WINDOW)
    }
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// Demote a device that has owned the handle for the whole probe window without
    /// delivering a sample. Gated on `is_idle_stable()` — the same window a device
    /// swap already requires — so a demotion can never land mid-handoff or while the
    /// program pipeline owns the device (ADR-0007 §5).
    pub(super) fn demote_untriggered_live(&mut self, now: Instant) {
        let Some(live) = self.live.as_ref() else {
            return;
        };
        if live.host.is_idle_stable() && live.is_untriggered(now) {
            if self.backend == cerastream_core::config::AudioBackend::Pipewire
                && self
                    .pipewire_retried_targets
                    .insert(live.capture_target.clone())
            {
                self.live = None;
                return;
            }
            self.untriggered.insert(live.device.clone());
        }
    }

    /// Every candidate has been demoted: there is nothing to meter, so the live host
    /// parks with a reason (never a frozen level) and the whole set is re-armed after
    /// a cool-down. Re-arming is safe precisely here — no working device is being
    /// interrupted — and it is what lets a receiver switched on later be picked up.
    pub(super) fn rearm_when_no_candidate_can_deliver(
        &mut self,
        candidates: &[MeterTarget],
        now: Instant,
    ) {
        let all_demoted = !candidates.is_empty()
            && candidates
                .iter()
                .all(|c| self.untriggered.contains(&c.device));
        if !all_demoted {
            self.retry_at = None;
            return;
        }
        match self.retry_at {
            None => self.retry_at = Some(now + SILENT_RETRY_WINDOW),
            // Dropping the host closes its ALSA handle before `reconcile` opens the
            // re-probed one, so the re-arm still holds exactly one handle. Deferred
            // while the lease is mid-handoff or the program owns the device: the
            // same idle-stable gate every other reselection uses.
            Some(at)
                if now >= at
                    && self
                        .live
                        .as_ref()
                        .is_none_or(|live| live.host.is_idle_stable()) =>
            {
                self.untriggered.clear();
                self.retry_at = None;
                self.live = None;
            }
            Some(_) => {}
        }
    }
}
