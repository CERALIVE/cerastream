//! The program in flight, and the rule every meter capture obeys around it.
//!
//! Split out of [`super`] so the coordinator module keeps only the meter's own
//! lease/lifecycle behaviour, the same cut [`crate::engine::meter_select`] made
//! for candidate policy.
//!
//! Releasing the sidecar is only HALF a handoff: if the very next reconcile is free to
//! take a card, a launch races its own meter, which is exactly the
//! `audio-device-unavailable` the board saw. The return leg is that race mirrored: the
//! program is still CLOSING the handle rather than opening it. So the claim spans the
//! whole session, from the first release until the engine reports the teardown finished,
//! and names no card: a mix opens inputs the launch does not name, and a running program
//! reopens a card that came back.
//!
//! That report is not always a verified release. Retirement reports only after the
//! pipeline verifiably reached NULL; an ordinary stop, a failed graph build and a failed
//! start without an attempt id report without that check.

use std::time::{Duration, Instant};

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::StartFailure;
use cerastream_ipc::events::Event;

use super::mode::MeterMode;
use super::program_report::ProgramReport;
use super::{AudioMeter, SidecarFactory};

/// Backstop on a launch. The engine resolves every start it begins, so this only
/// exists for the case where it cannot: a caller killed mid-launch must not strand the
/// meter off cards it would then never reopen. Comfortably above a real start (the
/// slowest board start measured 5.0 s, and the builder's own bounds sum to ~7 s) so it
/// never truncates a live launch.
pub(super) const LAUNCH_BARRIER_MAX: Duration = Duration::from_secs(30);

/// Backstop on a teardown, for the same reason and with the same generosity: `stop`
/// resolves every teardown it begins, so this only covers a caller that dies mid-stop.
/// Comfortably above a real teardown (control-thread joins plus a GStreamer NULL
/// transition).
const TEARDOWN_BARRIER_MAX: Duration = Duration::from_secs(30);

/// What a launch fixed about its program, until the engine reports it gone. The meter's
/// backend, the registry and the configuration may all change meanwhile, and none of
/// them says what the program holds.
pub(super) struct Program {
    pub(super) mode: MeterMode,
    /// What the program opens its cards through, which the meter may no longer use.
    backend: AudioBackend,
    /// `None` for a program without audio, and once a backstop expired.
    barrier: Option<Barrier>,
}

impl Program {
    pub(super) const fn new(mode: MeterMode, backend: AudioBackend) -> Self {
        Self {
            mode,
            backend,
            barrier: None,
        }
    }

    pub(super) fn into_last_report(self) -> Option<Event> {
        self.barrier.and_then(Barrier::into_last_report)
    }
}

/// The barrier of a lease-taking program, up until the engine resolves its launch
/// (`confirm_stream`) as failed or its teardown (`stream_released`) as finished. The
/// expiry is the liveness backstop for a caller that dies mid-launch or mid-stop
/// (ADR-0007 §5.2).
pub(super) enum Barrier {
    Transition {
        expires_at: Instant,
    },
    /// The program demonstrably owns its cards, so only a stop may end this state.
    Playing(Box<ProgramReport>),
}

impl Barrier {
    fn into_last_report(self) -> Option<Event> {
        match self {
            Self::Transition { .. } => None,
            Self::Playing(report) => report.last,
        }
    }
}

impl<F: SidecarFactory> AudioMeter<F> {
    pub(super) fn barrier(&self) -> Option<&Barrier> {
        self.program.as_ref()?.barrier.as_ref()
    }

    pub(super) fn program_report_mut(&mut self) -> Option<&mut ProgramReport> {
        match self.program.as_mut()?.barrier.as_mut()? {
            Barrier::Playing(report) => Some(report),
            Barrier::Transition { .. } => None,
        }
    }

    fn set_barrier(&mut self, barrier: Option<Barrier>) {
        if let Some(program) = self.program.as_mut() {
            program.barrier = barrier;
        }
    }

    /// Whether the program in flight bars every capture through `backend`: ALSA never
    /// shares a capture handle, and an ALSA program cannot open a card a PipeWire node
    /// is holding.
    pub(in crate::engine) fn barred(&self, backend: AudioBackend) -> bool {
        self.program.as_ref().is_some_and(|program| {
            program.barrier.is_some() && [program.backend, backend].contains(&AudioBackend::Alsa)
        })
    }

    /// A program is past its launch and not yet stopping.
    #[cfg(test)]
    pub(super) fn program_is_playing(&self) -> bool {
        matches!(self.barrier(), Some(Barrier::Playing(_)))
    }

    /// Whether the engine, not the lease's own bounded timer, resolves the transition
    /// the lease is in. The acquire timer reopens a card the program is still opening,
    /// and the restore timer parks the lease so the next reconcile reopens one the
    /// program is still closing: while a program is in flight, firing either IS the
    /// race, not the recovery from it.
    pub(super) fn engine_resolves_handoff(&self) -> bool {
        self.barred(self.backend)
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.host.is_acquiring() || live.host.is_restoring())
    }

    /// A lease-taking launch begins: hold every capture that cannot share its card
    /// off the device until the engine reports the program gone. A live, removed or
    /// quarantined one each gets its bounded release; `Err` is the typed
    /// `audio.device_busy` when any could not be confirmed, since a mix may open a card
    /// the mode does not name.
    pub(super) fn raise_barrier(&mut self, now: Instant) -> Result<(), &'static str> {
        self.set_barrier(Some(Barrier::Transition {
            expires_at: now + LAUNCH_BARRIER_MAX,
        }));
        self.release_barred_captures(now);
        // The lease hands an ALSA sidecar over itself. A PipeWire one has no lease, and an
        // ALSA program bars it too when the backend changed before the launch got here.
        if !self.uses_exclusive_lease() {
            self.release_barred_live(now);
        }
        if !self.barred_release_outstanding() {
            return Ok(());
        }
        self.lower_barrier();
        Err(StartFailure::DeviceBusy.as_str())
    }

    /// The program now plays and keeps the barrier for its whole session.
    pub(super) fn confirm_barrier(&mut self, now: Instant) {
        let lapsed = self.barrier().is_none();
        self.set_barrier(Some(Barrier::Playing(Box::new(ProgramReport::new(now)))));
        if lapsed {
            // The launch outlived its backstop and captures opened under it. The program
            // is already playing, so nothing can be refused: a release that is not
            // confirmed stays quarantined.
            self.release_barred_captures(now);
            self.release_barred_live(now);
        }
    }

    pub(super) fn barrier_teardown(&mut self, now: Instant) -> Option<Event> {
        self.program
            .as_mut()?
            .barrier
            .replace(Barrier::Transition {
                expires_at: now + TEARDOWN_BARRIER_MAX,
            })
            .and_then(Barrier::into_last_report)
    }

    /// The start was refused or a backstop lapsed: captures re-acquire on the next tick
    /// and every state is published again. A program that is gone takes its barrier along.
    pub(super) fn lower_barrier(&mut self) {
        self.set_barrier(None);
        self.targets.forget_published();
    }

    pub(super) fn expire_barrier(&mut self, now: Instant) {
        if matches!(self.barrier(), Some(Barrier::Transition { expires_at }) if now >= *expires_at)
        {
            self.lower_barrier();
        }
    }

    /// Give the single-preference sidecar its bounded release if the program bars it.
    fn release_barred_live(&mut self, now: Instant) {
        if self.barred(self.backend) {
            if let Some(live) = self.live.take() {
                self.retire_closing(live, now);
            }
        }
    }
}
