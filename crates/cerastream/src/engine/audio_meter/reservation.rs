//! The card a launch, a live session, or a teardown has claimed, and the rule the
//! idle meter obeys around it.
//!
//! Split out of [`super`] so the coordinator module keeps only the meter's own
//! lease/lifecycle behaviour — the same cut [`crate::engine::meter_select`] made
//! for candidate policy.
//!
//! A reservation exists because releasing the sidecar is only HALF a handoff: if
//! the very next reconcile is free to take the card straight back, a launch races
//! its own meter, which is exactly the `audio-device-unavailable` the board saw.
//! The return leg is that race mirrored — the program is still CLOSING the handle
//! rather than opening it — so the claim has to span the whole session, from the
//! first release to the positively-acked final one.

use std::time::{Duration, Instant};

use cerastream_core::sources::AlsaPcmSpec;

use super::{AudioMeter, SidecarFactory};

/// Backstop on a launch's device reservation. The engine resolves every start it
/// begins, so this only exists for the case where it cannot — a caller killed
/// mid-launch must not strand the meter on a card it would then never reopen.
/// Comfortably above a real start (the slowest board start measured 5.0 s, and the
/// builder's own bounds sum to ~7 s) so it never truncates a live launch.
pub(super) const LAUNCH_RESERVATION_MAX: Duration = Duration::from_secs(30);

/// Backstop on a teardown's device reservation, for the same reason and with the
/// same generosity: `stop` resolves every teardown it begins, so this only covers a
/// caller that dies mid-stop. Comfortably above a real teardown (control-thread
/// joins plus a GStreamer NULL transition).
pub(super) const TEARDOWN_RESERVATION_MAX: Duration = Duration::from_secs(30);

/// Which side of a session a reservation protects. Every phase is resolved
/// POSITIVELY by the engine — a launch by `confirm_stream`, a teardown by
/// `stream_released` — so while one is held the lease's own bounded timer must not
/// act on the card: firing it there IS the race, not the recovery from it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReservationPhase {
    Launch,
    Session,
    Teardown,
}

/// A card claimed by an in-flight launch, a live session, or a teardown.
pub(super) struct Reservation {
    device: String,
    phase: ReservationPhase,
    /// `None` for a live session: the program reached PLAYING and demonstrably owns
    /// the card, so only a stop may end that. A session reservation that expired on
    /// a timer would hand the card back underneath a running program — and every
    /// stream longer than the launch backstop then tore down unprotected.
    expires_at: Option<Instant>,
}

impl<F: SidecarFactory> AudioMeter<F> {
    /// Claim `device` for a launch that is about to begin. Taken FIRST and on every
    /// path, including the one where the meter holds no sidecar at all: ordering the
    /// handoff means the launch's card is off-limits for the whole launch window,
    /// not merely closed once at the top of it.
    pub(super) fn reserve_launch(&mut self, device: Option<&str>, now: Instant) {
        if !self.uses_exclusive_lease() {
            self.reserved = None;
            return;
        }
        self.reserved = device
            .map(str::trim)
            .filter(|device| !device.is_empty())
            .map(|device| Reservation {
                device: device.to_string(),
                phase: ReservationPhase::Launch,
                expires_at: Some(now + LAUNCH_RESERVATION_MAX),
            });
    }

    /// The launch resolved: the card belongs to the running program for as long as
    /// it runs, so the launch's backstop retires with it. Leaving that expiry armed
    /// is what left every stream longer than it tearing down unprotected.
    pub(super) fn promote_reservation_to_session(&mut self) {
        if let Some(reserved) = self.reserved.as_mut() {
            reserved.phase = ReservationPhase::Session;
            reserved.expires_at = None;
        }
    }

    /// Hold the program's card across teardown under a fresh backstop. Falls back to
    /// the streaming card when no reservation stands, so a stop is protected even if
    /// the launch's claim was already retired.
    pub(super) fn reserve_teardown(&mut self, now: Instant) {
        if !self.uses_exclusive_lease() {
            self.reserved = None;
            return;
        }
        let device = self
            .reserved
            .as_ref()
            .map(|reserved| reserved.device.clone())
            .or_else(|| self.streaming_device.clone());
        self.reserved = device.map(|device| Reservation {
            device,
            phase: ReservationPhase::Teardown,
            expires_at: Some(now + TEARDOWN_RESERVATION_MAX),
        });
    }

    pub(super) fn clear_reservation(&mut self) {
        self.reserved = None;
    }

    pub(super) fn expire_reservation(&mut self, now: Instant) {
        if self
            .reserved
            .as_ref()
            .is_some_and(|reserved| reserved.expires_at.is_some_and(|at| now >= at))
        {
            self.reserved = None;
        }
    }

    /// Whether `device` names the card a reservation holds.
    pub(super) fn is_reserved(&self, device: &str) -> bool {
        self.reserved.as_ref().is_some_and(|reserved| {
            AlsaPcmSpec::classify(device).same_endpoint(&AlsaPcmSpec::classify(&reserved.device))
        })
    }

    /// Whether an engine-driven transition is open on the lease right now, so its
    /// bounded timer must stand down.
    ///
    /// Deliberately NOT keyed on the live sidecar sitting on the reserved card. The
    /// lease is ONE machine for the whole meter, and the sidecar routinely sits
    /// elsewhere — a card demoted for never delivering (ADR-0007 §10) moves it while
    /// the program still launches on the card the config names. Keying on device
    /// equality let the acquire timeout fire through exactly that case, so the
    /// launch's own `confirm_stream` arrived as an out-of-order transition the FSM
    /// dropped and the session published no program levels at all.
    pub(super) fn engine_resolves_handoff(&self) -> bool {
        if !self.uses_exclusive_lease() {
            return false;
        }
        let Some(reserved) = self.reserved.as_ref() else {
            return false;
        };
        self.live.as_ref().is_some_and(|live| match reserved.phase {
            ReservationPhase::Launch => live.host.is_acquiring(),
            ReservationPhase::Teardown => live.host.is_restoring(),
            ReservationPhase::Session => false,
        })
    }
}
