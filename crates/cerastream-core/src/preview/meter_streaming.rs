//! The streaming leg's delivery watchdog: the half of ADR-0007 §10's
//! delivery confirmation that judges the PROGRAM's `level` tap rather than the
//! idle sidecar.
//!
//! Split out of [`super::audio_meter`] so that module holds only the lease
//! wiring. Owning the meter is a claim; delivering a sample is the proof — and a
//! program graph with no `level` tap at all would otherwise leave the meter
//! emitting NOTHING for a whole session, which an operator cannot tell apart
//! from a hung UI.

use std::time::{Duration, Instant};

use super::audio_meter::AudioMeterHost;
use super::levels::AudioLevel;
use super::meter_types::{MeterOwner, MeterSidecar, UnavailableReason};

/// How long the streaming leg may own the meter without delivering a sample before
/// the meter reports `unavailable`.
///
/// The streaming half of §10's delivery confirmation: owning the meter is a claim,
/// delivering a sample is the proof. A program graph carrying no `level` tap at all
/// (audio disabled, or embedded in a network ingest leg) would otherwise leave the
/// meter emitting NOTHING for the whole session — the operator sees a meter stuck
/// `pending` and cannot tell it apart from a hung UI. Generous next to the tap's
/// 10 Hz post interval, so only a real stall trips it.
const STREAMING_LEVEL_TIMEOUT: Duration = Duration::from_secs(2);

impl<S: MeterSidecar> AudioMeterHost<S> {
    /// Select program-tail reporting while a shared-capture backend keeps the
    /// sidecar running concurrently. This changes no lease state and performs no
    /// device open or close.
    pub fn set_concurrent_streaming(&mut self, active: bool, now: Instant) {
        let was_active = std::mem::replace(&mut self.concurrent_streaming, active);
        if active {
            self.arm_streaming_deadline(now);
        } else {
            self.streaming_deadline = None;
            if was_active {
                self.emit_lease_unavailable(None);
            }
        }
    }

    /// Feed a streaming-leg level (the program audio `level` tap) during `Active`.
    /// Ignored when neither the exclusive lease nor shared-capture routing selects
    /// the streaming leg.
    pub fn note_streaming_level(&mut self, level: AudioLevel, now: Instant) {
        if self.owner != Some(MeterOwner::Streaming) && !self.concurrent_streaming {
            return;
        }
        // Delivery, not emission: a sample the ≤10 Hz throttle drops still proves the
        // program leg is clocking audio, so it must clear the stall deadline too.
        self.arm_streaming_deadline(now);
        self.emit_level(MeterOwner::Streaming, level, now);
    }

    /// The streaming leg has owned the meter for a whole [`STREAMING_LEVEL_TIMEOUT`]
    /// without delivering a sample: report the gap rather than going silently dark.
    pub(super) fn check_streaming_delivery(&mut self, now: Instant) {
        if self.owner != Some(MeterOwner::Streaming) && !self.concurrent_streaming {
            self.streaming_deadline = None;
            return;
        }
        if self.streaming_deadline.is_some_and(|at| now >= at) {
            self.arm_streaming_deadline(now);
            self.emit_unavailable_reason(UnavailableReason::NoDevice);
        }
    }

    pub(super) fn arm_streaming_deadline(&mut self, now: Instant) {
        self.streaming_deadline = Some(now + STREAMING_LEVEL_TIMEOUT);
    }
}
