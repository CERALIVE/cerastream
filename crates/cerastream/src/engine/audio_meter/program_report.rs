//! The wire report and delivery clock for one playing program.

use std::time::{Duration, Instant};

use cerastream_core::preview::{AudioLevel, ProgramWatchdog};
use cerastream_ipc::audio_level::AudioInputLevel;
use cerastream_ipc::events::{Event, MeterOwner, MeterUnavailableReason};

use super::{AudioMeter, SidecarFactory};

pub(super) const EMIT_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct ProgramReport {
    watchdog: ProgramWatchdog,
    last_emit: Option<Instant>,
    pub(super) last: Option<Event>,
}

impl ProgramReport {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            watchdog: ProgramWatchdog::new(now),
            last_emit: None,
            last: None,
        }
    }

    pub(super) fn stall(&mut self, now: Instant) -> Vec<Event> {
        if !self.watchdog.stalled(now) {
            return Vec::new();
        }
        let event = Event::audio_level_unavailable(MeterUnavailableReason::NoDevice);
        if self.last.as_ref() != Some(&event) {
            return self.record(event);
        }
        Vec::new()
    }

    fn record(&mut self, event: Event) -> Vec<Event> {
        self.last = Some(event.clone());
        vec![event]
    }
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// What a tick reports. The playing program owns the topic, so only its stall; the
    /// captures still advanced their leases and delivery health. Called only after the
    /// Stop fence, so a fenced tick never writes the program's report or spends its stall.
    pub(in crate::engine) fn tick_report(
        &mut self,
        events: Vec<Event>,
        now: Instant,
    ) -> Vec<Event> {
        match self.program_report_mut() {
            Some(report) => report.stall(now),
            None => events,
        }
    }

    pub(in crate::engine) fn note_program_delivery(&mut self, now: Instant) {
        if let Some(report) = self.program_report_mut() {
            report.watchdog.delivered(now);
        }
    }

    pub(in crate::engine) fn publish_program_level(
        &mut self,
        (level, inputs): (AudioLevel, Vec<AudioInputLevel>),
        mix_identity: Option<String>,
        now: Instant,
    ) -> Vec<Event> {
        let identity = if inputs.is_empty() {
            self.streaming_identity.clone()
        } else {
            mix_identity
        };
        let Some(report) = self.program_report_mut() else {
            return Vec::new();
        };
        if report.watchdog.awaiting_recovery()
            || report
                .last_emit
                .is_some_and(|at| now.saturating_duration_since(at) < EMIT_INTERVAL)
            || (level.rms_db.is_empty() && level.peak_db.is_empty())
        {
            return Vec::new();
        }
        let mut event = Event::audio_level(
            MeterOwner::Streaming,
            identity,
            &level.rms_db,
            &level.peak_db,
        );
        if let Event::AudioLevel { inputs: slot, .. } = &mut event {
            *slot = inputs;
        }
        report.last_emit = Some(now);
        report.record(event)
    }

    /// An active subscriber must stop showing an ended program even if there
    /// is no idle host to publish the handoff. Replace, rather than repeat,
    /// the outgoing report.
    pub(super) fn report_program_end(
        &mut self,
        prior: Option<Event>,
        mut idle: Vec<Event>,
    ) -> Vec<Event> {
        if let Some(prior) = prior {
            if idle.is_empty() {
                let reason = if self.live.is_some() || self.targets.is_active() {
                    MeterUnavailableReason::Handoff
                } else {
                    MeterUnavailableReason::NoDevice
                };
                let end = Event::audio_level_unavailable(reason);
                if reason == MeterUnavailableReason::NoDevice {
                    self.ended = Some(end.clone());
                }
                idle.push(end);
            }
            if idle.first() == Some(&prior) {
                idle.remove(0);
            }
        }
        idle
    }
}
