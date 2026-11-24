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
//! whole session, from the first release to the positively-acked final one, and names
//! no card: a mix opens inputs the launch does not name, and a running program reopens
//! a card that came back.

use std::time::{Duration, Instant};

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::StartFailure;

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

/// A lease-taking session in flight, from its launch until teardown released the
/// device. The engine resolves a launch and a teardown POSITIVELY (`confirm_stream`,
/// `stream_released`); the expiry is the liveness backstop for a caller that dies
/// mid-launch or mid-stop (ADR-0007 §5.2).
#[derive(Clone, Copy)]
pub(super) struct Barrier {
    /// `None` while the program plays: it demonstrably owns its cards, so only a stop
    /// may end that.
    expires_at: Option<Instant>,
    /// Recorded at launch: a backend change does not move the cards a program holds.
    alsa_program: bool,
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// Whether the program in flight bars every capture through `backend`: ALSA never
    /// shares a capture handle, and an ALSA program cannot open a card a PipeWire node
    /// is holding.
    pub(super) fn barred(&self, backend: AudioBackend) -> bool {
        self.barrier
            .is_some_and(|barrier| barrier.alsa_program || matches!(backend, AudioBackend::Alsa))
    }

    /// A program is past its launch and not yet stopping.
    pub(super) fn program_is_playing(&self) -> bool {
        self.barrier
            .is_some_and(|barrier| barrier.expires_at.is_none())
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
    /// off the device until teardown completes. A live, removed or quarantined one
    /// each gets its bounded release; `Err` is the typed `audio.device_busy` when any
    /// could not be confirmed, since a mix may open a card the mode does not name.
    pub(super) fn raise_barrier(&mut self, now: Instant) -> Result<(), &'static str> {
        self.barrier = Some(Barrier {
            expires_at: Some(now + LAUNCH_BARRIER_MAX),
            alsa_program: self.uses_exclusive_lease(),
        });
        self.release_barred_captures(now);
        if !self.barred_release_outstanding() {
            return Ok(());
        }
        self.lower_barrier();
        Err(StartFailure::DeviceBusy.as_str())
    }

    /// The launch resolved: a program now playing keeps the barrier for its whole
    /// session; a failed one returns every card to the idle meter.
    pub(super) fn confirm_barrier(&mut self, started: bool, now: Instant) {
        if !started {
            self.lower_barrier();
            return;
        }
        let lapsed = self.barrier.is_none();
        self.advance_barrier(None);
        if lapsed {
            // The launch outlived its backstop and captures opened under it. The program
            // is already playing, so nothing can be refused: a release that is not
            // confirmed stays quarantined.
            self.release_barred_captures(now);
            if self.barred(self.backend) {
                if let Some(live) = self.live.take() {
                    self.retire_closing(live, now);
                }
            }
        }
    }

    pub(super) fn barrier_teardown(&mut self, now: Instant) {
        self.advance_barrier(Some(now + TEARDOWN_BARRIER_MAX));
    }

    fn advance_barrier(&mut self, expires_at: Option<Instant>) {
        let alsa_program = self
            .barrier
            .map_or(self.uses_exclusive_lease(), |barrier| barrier.alsa_program);
        self.barrier = Some(Barrier {
            expires_at,
            alsa_program,
        });
    }

    /// Teardown released the device (or the launch failed): captures re-acquire on
    /// the next tick and every state is published again.
    pub(super) fn lower_barrier(&mut self) {
        self.barrier = None;
        self.targets.forget_published();
    }

    pub(super) fn expire_barrier(&mut self, now: Instant) {
        if self
            .barrier
            .is_some_and(|barrier| barrier.expires_at.is_some_and(|at| now >= at))
        {
            self.lower_barrier();
        }
    }
}
