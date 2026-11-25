//! The streaming leg's delivery watchdog: the half of ADR-0007 §10's
//! delivery confirmation that judges the PROGRAM's `level` tap rather than the
//! idle sidecar.
//!
//! Owning the meter is a claim; delivering a sample is the proof. A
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

/// Delivery deadline for one playing program, independent of its capture host.
pub struct ProgramWatchdog(Option<Instant>);

impl ProgramWatchdog {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self(Some(now + STREAMING_LEVEL_TIMEOUT))
    }

    pub fn delivered(&mut self, now: Instant) {
        *self = Self::new(now);
    }

    /// A stalled program needs a new delivery, not a previously buffered frame.
    #[must_use]
    pub fn awaiting_recovery(&self) -> bool {
        self.0.is_none()
    }

    /// Signal once at the deadline, until another program sample arrives.
    pub fn stalled(&mut self, now: Instant) -> bool {
        if self.0.is_some_and(|deadline| now >= deadline) {
            self.0 = None;
            return true;
        }
        false
    }
}

impl<S: MeterSidecar> AudioMeterHost<S> {
    /// Feed the program tap when this host owns the complete reporting handoff.
    pub fn note_streaming_level(&mut self, level: AudioLevel, now: Instant) {
        let Some(watchdog) = self.streaming_watchdog.as_mut() else {
            return;
        };
        // Delivery, not emission: a sample the ≤10 Hz throttle drops still proves the
        // program leg is clocking audio, so it must clear the stall deadline too.
        watchdog.delivered(now);
        self.emit_level(MeterOwner::Streaming, level, now);
    }

    /// The streaming leg has owned the meter for a whole [`STREAMING_LEVEL_TIMEOUT`]
    /// without delivering a sample: report the gap rather than going silently dark.
    pub(super) fn check_streaming_delivery(&mut self, now: Instant) {
        if self
            .streaming_watchdog
            .as_mut()
            .is_some_and(|watchdog| watchdog.stalled(now))
        {
            self.emit_unavailable_reason(UnavailableReason::NoDevice);
        }
    }
}
