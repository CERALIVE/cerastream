//! Per-source state machine — the pure-logic heart of the input switcher.
//!
//! Transcribed verbatim from **`docs/ARCHITECTURE.md` Diagram 3** (the
//! input-switching `stateDiagram-v2`). Every source the switcher tracks owns one
//! [`SourceState`]; transitions are driven by `fallbackswitch` health and the
//! `DeviceRegistry` hotplug events from `sources` (Task 23's
//! [`DeviceEvent::SourceLost`](crate::sources::DeviceEvent::SourceLost)).
//!
//! This module has **no GStreamer dependency** — it is deterministic, fully unit
//! testable, and is exercised by a table-driven full-matrix test
//! (`tests/switching_state.rs`).
//!
//! ## State / event mapping (Diagram 3)
//!
//! | Diagram 3 | [`SourceState`] | meaning |
//! |-----------|-----------------|---------|
//! | `PRE_ROLL` | [`SourceState::Probing`] | buffering, not yet eligible |
//! | `STANDBY`  | [`SourceState::Standby`] | pre-rolled, healthy, ready to take over |
//! | `ACTIVE`   | [`SourceState::Active`]  | on-air — the program leg feeds this source |
//! | `FAILING`  | [`SourceState::Unhealthy`] | health check missed, grace period |
//! | `DEAD`     | [`SourceState::Lost`]    | grace exhausted or device removed |
//!
//! The twelve legal edges are the only transitions [`transition`] accepts; every
//! other `(state, trigger)` pair is rejected with a typed
//! [`SwitchError::IllegalTransition`].

use std::fmt;

/// One capture source's lifecycle state. See the module docs for the Diagram 3
/// mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceState {
    /// `PRE_ROLL` — the leg is buffering; not yet eligible to go on-air.
    Probing,
    /// `STANDBY` — pre-rolled and healthy; can take over with no negotiation delay.
    Standby,
    /// `ACTIVE` — on-air; the program leg forwards this source's buffers.
    Active,
    /// `FAILING` — a health check was missed; inside the grace window.
    Unhealthy,
    /// `DEAD` — grace exhausted or the device was removed.
    Lost,
}

impl SourceState {
    /// Every state, for exhaustive enumeration in the matrix test.
    pub const ALL: [SourceState; 5] = [
        SourceState::Probing,
        SourceState::Standby,
        SourceState::Active,
        SourceState::Unhealthy,
        SourceState::Lost,
    ];

    /// Stable lowercase identifier (telemetry / logs).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            SourceState::Probing => "probing",
            SourceState::Standby => "standby",
            SourceState::Active => "active",
            SourceState::Unhealthy => "unhealthy",
            SourceState::Lost => "lost",
        }
    }

    /// `true` while the source can carry the program output (only [`Active`]).
    ///
    /// [`Active`]: SourceState::Active
    #[must_use]
    pub const fn is_on_air(self) -> bool {
        matches!(self, SourceState::Active)
    }

    /// `true` when the source is pre-rolled and eligible for a seamless switch.
    #[must_use]
    pub const fn is_eligible(self) -> bool {
        matches!(self, SourceState::Standby)
    }
}

impl fmt::Display for SourceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// The stimulus that drives a [`SourceState`] transition.
///
/// Triggers are produced by the [`SwitchEngine`](crate::switching::SwitchEngine)
/// from `fallbackswitch` health notifications, `DeviceRegistry` events, and
/// operator `switch-input` commands. The two `Recover*` variants disambiguate the
/// `FAILING → {ACTIVE, STANDBY}` fork in Diagram 3 (recovered-in-place vs.
/// recovered-after-a-failover-already-moved-on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Trigger {
    /// Pre-roll completed (first keyframe received): `PRE_ROLL → STANDBY`.
    PreRolled,
    /// Selected to go on-air (manual switch or failover): `STANDBY → ACTIVE`.
    Activate,
    /// Another source took over: `ACTIVE → STANDBY` (the ≤2-frame switch contract).
    Yield,
    /// Health check missed / no frame within the deadline: `→ FAILING`.
    HealthMissed,
    /// Health restored while still the on-air source (no failover happened):
    /// `FAILING → ACTIVE`.
    RecoverActive,
    /// Health restored after a failover already moved the program elsewhere:
    /// `FAILING → STANDBY`.
    RecoverStandby,
    /// Grace period exhausted with no recovery: `FAILING → DEAD`.
    GraceExpired,
    /// Device removed (hotplug unplug / `SourceLost`): `→ DEAD`.
    Removed,
    /// Device re-attached (hotplug re-plug): `DEAD → PRE_ROLL`.
    Reattached,
}

impl Trigger {
    /// Every trigger, for exhaustive enumeration in the matrix test.
    pub const ALL: [Trigger; 9] = [
        Trigger::PreRolled,
        Trigger::Activate,
        Trigger::Yield,
        Trigger::HealthMissed,
        Trigger::RecoverActive,
        Trigger::RecoverStandby,
        Trigger::GraceExpired,
        Trigger::Removed,
        Trigger::Reattached,
    ];

    /// Stable lowercase identifier (telemetry / logs).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Trigger::PreRolled => "pre-rolled",
            Trigger::Activate => "activate",
            Trigger::Yield => "yield",
            Trigger::HealthMissed => "health-missed",
            Trigger::RecoverActive => "recover-active",
            Trigger::RecoverStandby => "recover-standby",
            Trigger::GraceExpired => "grace-expired",
            Trigger::Removed => "removed",
            Trigger::Reattached => "reattached",
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// The full legal transition table — Diagram 3's twelve edges, in source order.
///
/// Public so the matrix test can fold it into an expectation and so the engine
/// can be reasoned about against a single source of truth. [`transition`] is the
/// executable form of exactly these rows.
pub const LEGAL_TRANSITIONS: [(SourceState, Trigger, SourceState); 12] = [
    // PRE_ROLL
    (
        SourceState::Probing,
        Trigger::PreRolled,
        SourceState::Standby,
    ),
    (SourceState::Probing, Trigger::Removed, SourceState::Lost),
    // STANDBY
    (SourceState::Standby, Trigger::Activate, SourceState::Active),
    (
        SourceState::Standby,
        Trigger::HealthMissed,
        SourceState::Unhealthy,
    ),
    (SourceState::Standby, Trigger::Removed, SourceState::Lost),
    // ACTIVE
    (
        SourceState::Active,
        Trigger::HealthMissed,
        SourceState::Unhealthy,
    ),
    (SourceState::Active, Trigger::Yield, SourceState::Standby),
    // FAILING
    (
        SourceState::Unhealthy,
        Trigger::RecoverActive,
        SourceState::Active,
    ),
    (
        SourceState::Unhealthy,
        Trigger::RecoverStandby,
        SourceState::Standby,
    ),
    (
        SourceState::Unhealthy,
        Trigger::GraceExpired,
        SourceState::Lost,
    ),
    (SourceState::Unhealthy, Trigger::Removed, SourceState::Lost),
    // DEAD
    (SourceState::Lost, Trigger::Reattached, SourceState::Probing),
];

/// Errors raised by the switching state machine and engine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SwitchError {
    #[error("switch property rejected: {0}")]
    Property(String),
    /// A `(state, trigger)` pair that is not one of the twelve legal edges.
    #[error("illegal transition: {trigger} is not valid from {state}")]
    IllegalTransition {
        /// The state the source was in.
        state: SourceState,
        /// The trigger that was rejected.
        trigger: Trigger,
    },

    /// An operator/command referenced a source id the engine does not track.
    #[error("unknown source: {0}")]
    UnknownSource(String),

    /// A manual `switch-input` targeted a source that is not pre-rolled
    /// (eligible). Only a [`Standby`](SourceState::Standby) source can go on-air
    /// without a negotiation delay.
    #[error("source {id} is not switchable (state {state}, expected standby)")]
    NotSwitchable {
        /// The targeted source id.
        id: String,
        /// Its current state.
        state: SourceState,
    },

    /// A removal targeted the source that is currently on air. Dropping it would
    /// take the program output away with no
    /// [`SwitchOccurred`](crate::switching::SwitchEvent::SwitchOccurred) to
    /// explain it, so the engine refuses: move the program elsewhere first.
    #[error("source {id} is on air and cannot be removed")]
    ActiveSource {
        /// The targeted source id.
        id: String,
    },
}

/// Apply one [`Trigger`] to one [`SourceState`].
///
/// Returns the next state for a legal edge, or
/// [`SwitchError::IllegalTransition`] for any of the 33 illegal `(state,
/// trigger)` pairs. This is the executable form of [`LEGAL_TRANSITIONS`].
///
/// # Errors
/// [`SwitchError::IllegalTransition`] when `(state, trigger)` is not one of the
/// twelve legal edges in Diagram 3.
pub fn transition(state: SourceState, trigger: Trigger) -> Result<SourceState, SwitchError> {
    use SourceState::{Active, Lost, Probing, Standby, Unhealthy};
    use Trigger::{
        Activate, GraceExpired, HealthMissed, PreRolled, Reattached, RecoverActive, RecoverStandby,
        Removed, Yield,
    };

    let next = match (state, trigger) {
        (Probing, PreRolled) => Standby,
        (Probing, Removed) => Lost,

        (Standby, Activate) => Active,
        (Standby, HealthMissed) => Unhealthy,
        (Standby, Removed) => Lost,

        (Active, HealthMissed) => Unhealthy,
        (Active, Yield) => Standby,

        (Unhealthy, RecoverActive) => Active,
        (Unhealthy, RecoverStandby) => Standby,
        (Unhealthy, GraceExpired) => Lost,
        (Unhealthy, Removed) => Lost,

        (Lost, Reattached) => Probing,

        (state, trigger) => return Err(SwitchError::IllegalTransition { state, trigger }),
    };
    Ok(next)
}

/// `true` iff `(state, trigger)` is one of the twelve legal edges.
#[must_use]
pub fn is_legal(state: SourceState, trigger: Trigger) -> bool {
    transition(state, trigger).is_ok()
}
