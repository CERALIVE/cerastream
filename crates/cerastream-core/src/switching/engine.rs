//! [`SwitchEngine`] — the multi-source orchestrator over the per-source
//! [`state`](crate::switching::state) machine.
//!
//! The engine tracks every source's [`SourceState`], owns the active selection,
//! and turns operator commands and runtime signals into ordered
//! [`SwitchEvent`]s. It is **pure logic** — no GStreamer — so the failover policy
//! is exhaustively unit tested (`tests/switching_engine.rs`); the live
//! [`SwitchGraph`](crate::switching::graph) is the actuator that applies a
//! [`SwitchEvent::SwitchOccurred`] to `fallbackswitch`'s `active-pad`.
//!
//! ## Policy guarantees (Task 25)
//!
//! * **Manual switch is sticky.** [`switch_to`](SwitchEngine::switch_to) moves the
//!   program and never schedules an automatic move back.
//! * **Failover on death.** When the on-air source's device is removed
//!   ([`source_lost`](SwitchEngine::source_lost)) the engine emits
//!   [`SwitchEvent::SourceLost`] *then* [`SwitchEvent::SwitchOccurred`] (in that
//!   order) and hands the program to the fallback.
//! * **No auto-switch-back.** A recovered source raises
//!   [`SwitchEvent::SourceRecovered`] but the program stays put unless an operator
//!   issues a new switch. This holds regardless of `fallbackswitch` priority,
//!   which is why the engine drives `active-pad` manually rather than leaning on
//!   the element's priority auto-switch.
//! * **Retention is explicit.** A lost source keeps its slot so the same id can
//!   return via [`SwitchEngine::source_reattached`]; an id that will never return
//!   is dropped by [`SwitchEngine::remove_source`]. Those are the only two
//!   outcomes — nothing expires on its own, so a caller that tears a source down
//!   for good owes the engine a `remove_source`.

use std::collections::BTreeSet;
use std::collections::HashMap;

use super::policy::{FallbackKind, SwitchPolicy};
use super::state::{transition, SourceState, SwitchError, Trigger};

/// Why the program moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchReason {
    /// An operator `switch-input` command (sticky).
    Manual,
    /// Automatic failover after the on-air source degraded or died.
    Failover,
}

impl SwitchReason {
    /// Stable lowercase identifier (telemetry / the IPC `switch.reason` field).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            SwitchReason::Manual => "manual",
            SwitchReason::Failover => "failover",
        }
    }
}

/// An observable outcome of feeding a command/signal to the [`SwitchEngine`].
///
/// The IPC layer maps these onto the `switch` / `device` / `error` event topics
/// (`docs/adr/schema.md`); `switch_gap_ms` telemetry rides alongside a
/// [`SwitchOccurred`](SwitchEvent::SwitchOccurred) once the live graph measures
/// the pad-probe gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchEvent {
    /// A source changed [`SourceState`].
    StateChanged {
        /// Source id.
        id: String,
        /// Previous state.
        from: SourceState,
        /// New state.
        to: SourceState,
    },
    /// The program output moved from `from` (if any) to `to`.
    SwitchOccurred {
        /// The outgoing source id, if there was one.
        from: Option<String>,
        /// The incoming on-air source id.
        to: String,
        /// Manual or failover.
        reason: SwitchReason,
    },
    /// The on-air source's device was removed; failover is about to run. Always
    /// emitted before the [`SwitchOccurred`](SwitchEvent::SwitchOccurred) it
    /// triggers.
    SourceLost {
        /// The id of the source that was lost.
        id: String,
    },
    /// A previously degraded/lost source is healthy and on standby again. The
    /// active source is intentionally left unchanged (no auto-switch-back).
    SourceRecovered {
        /// The id of the source that recovered.
        id: String,
    },
    /// The on-air source died and there was no eligible fallback; the program has
    /// no source. Surfaces as a runtime error event to the operator.
    FailoverUnavailable {
        /// The id of the source that was lost.
        lost: String,
    },
}

/// What happens to the active selection when a failover finds no fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeepOnFailure {
    /// The source is merely degraded: keep it on air so it can recover in place.
    StayOnAir,
    /// The source is dead: the program goes dark (no active source).
    GoDark,
}

/// Tracks every source's state, the active selection, and the failover policy.
#[derive(Debug, Clone)]
pub struct SwitchEngine {
    states: HashMap<String, SourceState>,
    order: Vec<String>,
    active: Option<String>,
    policy: SwitchPolicy,
    awaiting_recovery: BTreeSet<String>,
}

impl SwitchEngine {
    /// Build an engine with the given failover policy.
    #[must_use]
    pub fn new(policy: SwitchPolicy) -> Self {
        Self {
            states: HashMap::new(),
            order: Vec::new(),
            active: None,
            policy,
            awaiting_recovery: BTreeSet::new(),
        }
    }

    /// The id currently on air, if any.
    #[must_use]
    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// The state of `id`, if the engine tracks it.
    #[must_use]
    pub fn state(&self, id: &str) -> Option<SourceState> {
        self.states.get(id).copied()
    }

    /// The configured failover policy.
    #[must_use]
    pub fn policy(&self) -> &SwitchPolicy {
        &self.policy
    }

    /// Source ids that are pre-rolled and eligible for a switch, in priority order.
    #[must_use]
    pub fn standby_ids(&self) -> Vec<&str> {
        self.order
            .iter()
            .filter(|id| self.states.get(*id) == Some(&SourceState::Standby))
            .map(String::as_str)
            .collect()
    }

    /// Every source id the engine still tracks, in priority order — including the
    /// [`Lost`](SourceState::Lost) ones it is holding open for a
    /// [`source_reattached`](SwitchEngine::source_reattached). This is what
    /// [`remove_source`](SwitchEngine::remove_source) shrinks, so it is also the
    /// observable an operator or a test uses to see the engine's retention.
    #[must_use]
    pub fn tracked_ids(&self) -> Vec<&str> {
        self.order.iter().map(String::as_str).collect()
    }

    /// Register a freshly discovered source (`DeviceAdded` for a new device). The
    /// source starts in [`SourceState::Probing`]. Re-registering a known,
    /// non-lost source is a no-op; a *lost* source comes back via
    /// [`source_reattached`](SwitchEngine::source_reattached).
    pub fn add_source(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        if self.states.contains_key(id) {
            return Ok(Vec::new());
        }
        self.states.insert(id.to_string(), SourceState::Probing);
        self.order.push(id.to_string());
        Ok(Vec::new())
    }

    /// Forget `id` completely — the counterpart to
    /// [`add_source`](SwitchEngine::add_source), and the only way an entry ever
    /// leaves the engine. Returns whether the engine was tracking `id`.
    ///
    /// [`source_lost`](SwitchEngine::source_lost) deliberately does **not** do
    /// this: a lost source keeps its slot precisely so the same id can come back
    /// through [`source_reattached`](SwitchEngine::source_reattached). Removal is
    /// for a source that will never return *under this id* — a device that
    /// re-enumerated under a different node path, or a route the operator
    /// replaced with a different device. Without it those ids accumulate for the
    /// lifetime of the session.
    ///
    /// Relative priority order of the surviving sources is preserved, so a
    /// [`NextPriority`](FallbackKind::NextPriority) failover picks exactly the
    /// source it would have picked with `id` still present. Removing a source
    /// that was eligible does withdraw it as a fallback candidate — that is the
    /// intended meaning of removal, not a side effect.
    ///
    /// No [`SwitchEvent`] is emitted: removal is bookkeeping, and refusing the
    /// on-air source makes it structurally incapable of moving the program.
    ///
    /// # Errors
    /// [`SwitchError::ActiveSource`] if `id` is the source currently on air.
    /// Switch or fail the program away from it first.
    pub fn remove_source(&mut self, id: &str) -> Result<bool, SwitchError> {
        if self.active.as_deref() == Some(id) {
            return Err(SwitchError::ActiveSource { id: id.to_string() });
        }
        if self.states.remove(id).is_none() {
            return Ok(false);
        }
        self.order.retain(|known| known != id);
        self.awaiting_recovery.remove(id);
        Ok(true)
    }

    /// Pre-roll completed for `id` (`fallbackswitch` pad healthy / first keyframe):
    /// [`Probing`](SourceState::Probing) → [`Standby`](SourceState::Standby). If
    /// the source was returning from a loss, this is the point it becomes usable
    /// again and a [`SourceRecovered`](SwitchEvent::SourceRecovered) is emitted.
    pub fn pre_rolled(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let mut events = Vec::new();
        self.step(&mut events, id, Trigger::PreRolled)?;
        if self.awaiting_recovery.remove(id) {
            events.push(SwitchEvent::SourceRecovered { id: id.to_string() });
        }
        Ok(events)
    }

    /// Operator `switch-input`: move the program to `id`. Sticky — never schedules
    /// a move back.
    ///
    /// # Errors
    /// [`SwitchError::UnknownSource`] if `id` is not tracked;
    /// [`SwitchError::NotSwitchable`] if `id` is not pre-rolled
    /// ([`Standby`](SourceState::Standby)).
    pub fn switch_to(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let target = self
            .states
            .get(id)
            .copied()
            .ok_or_else(|| SwitchError::UnknownSource(id.to_string()))?;

        if self.active.as_deref() == Some(id) {
            return Ok(Vec::new());
        }
        if target != SourceState::Standby {
            return Err(SwitchError::NotSwitchable {
                id: id.to_string(),
                state: target,
            });
        }

        let mut events = Vec::new();
        let prev = self.active.clone();
        if let Some(prev_id) = prev.clone() {
            self.step(&mut events, &prev_id, Trigger::Yield)?;
        }
        self.step(&mut events, id, Trigger::Activate)?;
        self.active = Some(id.to_string());
        events.push(SwitchEvent::SwitchOccurred {
            from: prev,
            to: id.to_string(),
            reason: SwitchReason::Manual,
        });
        Ok(events)
    }

    /// A health check was missed for `id` (`fallbackswitch` `is-healthy=false`).
    /// The source goes [`Unhealthy`](SourceState::Unhealthy); if it was on air, the
    /// program fails over to the fallback (the device is assumed still present, so
    /// no [`SourceLost`](SwitchEvent::SourceLost) — the source may yet recover).
    pub fn health_missed(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let mut events = Vec::new();
        let was_active = self.active.as_deref() == Some(id);
        self.step(&mut events, id, Trigger::HealthMissed)?;
        if was_active {
            // Degraded, not dead: if no fallback takes over, the source stays on
            // air so it can recover in place (Diagram 3 FAILING -> ACTIVE).
            self.failover_from(id, &mut events, KeepOnFailure::StayOnAir);
        }
        Ok(events)
    }

    /// Health restored for `id` (`fallbackswitch` `is-healthy=true`). Recovers in
    /// place ([`Unhealthy`](SourceState::Unhealthy) →
    /// [`Active`](SourceState::Active)) if it is still the on-air source, otherwise
    /// returns to [`Standby`](SourceState::Standby) and emits
    /// [`SourceRecovered`](SwitchEvent::SourceRecovered). Never auto-switches back.
    pub fn health_restored(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let mut events = Vec::new();
        if self.active.as_deref() == Some(id) {
            self.step(&mut events, id, Trigger::RecoverActive)?;
        } else {
            self.step(&mut events, id, Trigger::RecoverStandby)?;
            self.awaiting_recovery.remove(id);
            events.push(SwitchEvent::SourceRecovered { id: id.to_string() });
        }
        Ok(events)
    }

    /// The grace window expired for an unhealthy `id`:
    /// [`Unhealthy`](SourceState::Unhealthy) → [`Lost`](SourceState::Lost). If the
    /// source was still the (fallback-less) on-air source, it is declared lost and
    /// a fresh failover is attempted.
    pub fn grace_expired(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let mut events = Vec::new();
        let was_active = self.active.as_deref() == Some(id);
        self.step(&mut events, id, Trigger::GraceExpired)?;
        if was_active {
            events.push(SwitchEvent::SourceLost { id: id.to_string() });
            self.awaiting_recovery.insert(id.to_string());
            self.failover_from(id, &mut events, KeepOnFailure::GoDark);
        }
        Ok(events)
    }

    /// The device backing `id` was removed (`DeviceRegistry` `SourceLost` /
    /// `DeviceRemoved`). If `id` was on air, the program fails over: this emits
    /// [`SourceLost`](SwitchEvent::SourceLost) **then**
    /// [`SwitchOccurred`](SwitchEvent::SwitchOccurred). A non-active source simply
    /// transitions to [`Lost`](SourceState::Lost).
    pub fn source_lost(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let cur = self
            .states
            .get(id)
            .copied()
            .ok_or_else(|| SwitchError::UnknownSource(id.to_string()))?;
        let mut events = Vec::new();

        if self.active.as_deref() == Some(id) {
            // ACTIVE has no direct edge to DEAD (Diagram 3): route the yank through
            // FAILING first, then DEAD, then fail over.
            if cur == SourceState::Active {
                self.step(&mut events, id, Trigger::HealthMissed)?;
            }
            self.step(&mut events, id, Trigger::Removed)?;
            events.push(SwitchEvent::SourceLost { id: id.to_string() });
            self.awaiting_recovery.insert(id.to_string());
            self.failover_from(id, &mut events, KeepOnFailure::GoDark);
        } else {
            self.step(&mut events, id, Trigger::Removed)?;
        }
        Ok(events)
    }

    /// The device backing a lost `id` re-attached (`DeviceMonitor` hotplug):
    /// [`Lost`](SourceState::Lost) → [`Probing`](SourceState::Probing). The source
    /// is now re-probing; it becomes switch-eligible (and raises
    /// [`SourceRecovered`](SwitchEvent::SourceRecovered)) when it next pre-rolls.
    /// The active source is left unchanged.
    pub fn source_reattached(&mut self, id: &str) -> Result<Vec<SwitchEvent>, SwitchError> {
        let mut events = Vec::new();
        self.step(&mut events, id, Trigger::Reattached)?;
        Ok(events)
    }

    fn failover_from(&mut self, lost: &str, events: &mut Vec<SwitchEvent>, keep: KeepOnFailure) {
        match self.pick_fallback(lost) {
            Some(fallback) => self.activate_fallback(lost, &fallback, events, keep),
            None => self.go_unavailable(lost, events, keep),
        }
    }

    fn activate_fallback(
        &mut self,
        lost: &str,
        fallback: &str,
        events: &mut Vec<SwitchEvent>,
        keep: KeepOnFailure,
    ) {
        if self.step(events, fallback, Trigger::Activate).is_err() {
            self.go_unavailable(lost, events, keep);
            return;
        }
        self.active = Some(fallback.to_string());
        events.push(SwitchEvent::SwitchOccurred {
            from: Some(lost.to_string()),
            to: fallback.to_string(),
            reason: SwitchReason::Failover,
        });
    }

    fn go_unavailable(&mut self, lost: &str, events: &mut Vec<SwitchEvent>, keep: KeepOnFailure) {
        self.active = match keep {
            KeepOnFailure::StayOnAir => Some(lost.to_string()),
            KeepOnFailure::GoDark => None,
        };
        events.push(SwitchEvent::FailoverUnavailable {
            lost: lost.to_string(),
        });
    }

    fn pick_fallback(&self, exclude: &str) -> Option<String> {
        let eligible =
            |id: &str| id != exclude && self.states.get(id) == Some(&SourceState::Standby);
        match &self.policy.fallback {
            FallbackKind::Designated(id) => eligible(id).then(|| id.clone()),
            FallbackKind::NextPriority => self.order.iter().find(|id| eligible(id)).cloned(),
        }
    }

    fn step(
        &mut self,
        events: &mut Vec<SwitchEvent>,
        id: &str,
        trigger: Trigger,
    ) -> Result<SourceState, SwitchError> {
        let cur = self
            .states
            .get(id)
            .copied()
            .ok_or_else(|| SwitchError::UnknownSource(id.to_string()))?;
        let next = transition(cur, trigger)?;
        self.states.insert(id.to_string(), next);
        events.push(SwitchEvent::StateChanged {
            id: id.to_string(),
            from: cur,
            to: next,
        });
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switching::policy::SwitchPolicy;

    #[test]
    fn failover_activation_error_surfaces_unavailable_not_forced_active() {
        let mut engine = SwitchEngine::new(SwitchPolicy::default());
        engine.add_source("on_air").expect("add on_air");
        engine.pre_rolled("on_air").expect("pre-roll on_air");
        engine.switch_to("on_air").expect("air on_air");
        assert_eq!(engine.active(), Some("on_air"));

        let mut events = Vec::new();
        engine.activate_fallback("on_air", "ghost", &mut events, KeepOnFailure::GoDark);

        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SwitchEvent::SwitchOccurred { .. })),
            "a fallback that cannot be activated must not report a switch"
        );
        assert!(
            events.iter().any(
                |e| matches!(e, SwitchEvent::FailoverUnavailable { lost } if lost == "on_air")
            ),
            "a failed activation must surface FailoverUnavailable"
        );
        assert_eq!(engine.active(), None, "GoDark keeps no source on air");
    }

    /// `order` and `states` are two views of one set; `awaiting_recovery` is a
    /// subset. Every test below asserts against this, so it is named once.
    fn assert_collections_agree(engine: &SwitchEngine) {
        let ordered: BTreeSet<&String> = engine.order.iter().collect();
        assert_eq!(
            ordered.len(),
            engine.order.len(),
            "order must not hold duplicates: {:?}",
            engine.order
        );
        let keyed: BTreeSet<&String> = engine.states.keys().collect();
        assert_eq!(ordered, keyed, "order and states must track the same ids");
        assert!(
            engine.awaiting_recovery.iter().all(|id| keyed.contains(id)),
            "awaiting_recovery must not outlive states: {:?}",
            engine.awaiting_recovery
        );
    }

    /// Every collection a source touches is released, not just the state map.
    #[test]
    fn remove_source_releases_states_order_and_awaiting_recovery() {
        let mut engine = SwitchEngine::new(SwitchPolicy::default());
        engine.add_source("gone").expect("add gone");
        engine.pre_rolled("gone").expect("pre-roll gone");
        engine.switch_to("gone").expect("air gone");
        engine.source_lost("gone").expect("lose gone");

        assert!(
            engine.awaiting_recovery.contains("gone"),
            "losing the on-air source arms awaiting_recovery"
        );

        assert!(engine.remove_source("gone").expect("remove gone"));

        assert!(engine.states.is_empty(), "states: {:?}", engine.states);
        assert!(engine.order.is_empty(), "order: {:?}", engine.order);
        assert!(
            engine.awaiting_recovery.is_empty(),
            "awaiting_recovery: {:?}",
            engine.awaiting_recovery
        );
        assert_collections_agree(&engine);
    }

    /// The regression guard for the growth this API exists to stop: a session
    /// that churns sources — a camera re-enumerating under a fresh node path on
    /// every replug, or a composition route repointed at a new device — must not
    /// leave the engine larger than it found it.
    #[test]
    fn repeated_add_remove_cycles_stay_bounded() {
        const CYCLES: usize = 250;

        let mut engine = SwitchEngine::new(SwitchPolicy::default());
        engine.add_source("resident").expect("add resident");
        engine.pre_rolled("resident").expect("pre-roll resident");
        engine.switch_to("resident").expect("air resident");

        let baseline = engine.states.len();
        assert_eq!(baseline, 1);

        for cycle in 0..CYCLES {
            let churned = format!("/dev/video{}", cycle + 1);
            engine.add_source(&churned).expect("add churned");
            engine.pre_rolled(&churned).expect("pre-roll churned");
            engine.source_lost(&churned).expect("lose churned");
            assert!(engine.remove_source(&churned).expect("remove churned"));

            assert_eq!(
                engine.states.len(),
                baseline,
                "states grew on cycle {cycle}: {:?}",
                engine.states
            );
            assert_eq!(
                engine.order.len(),
                baseline,
                "order grew on cycle {cycle}: {:?}",
                engine.order
            );
            assert!(
                engine.awaiting_recovery.is_empty(),
                "awaiting_recovery grew on cycle {cycle}: {:?}",
                engine.awaiting_recovery
            );
            assert_collections_agree(&engine);
        }

        assert_eq!(engine.tracked_ids(), vec!["resident"]);
        assert_eq!(engine.active(), Some("resident"));
    }

    /// Non-vacuity: the same churn WITHOUT the removal grows without bound, so
    /// the guard above is measuring something real.
    #[test]
    fn repeated_add_without_remove_is_the_growth_this_guards() {
        const CYCLES: usize = 250;

        let mut engine = SwitchEngine::new(SwitchPolicy::default());
        for cycle in 0..CYCLES {
            let churned = format!("/dev/video{}", cycle + 1);
            engine.add_source(&churned).expect("add churned");
            engine.pre_rolled(&churned).expect("pre-roll churned");
            engine.source_lost(&churned).expect("lose churned");
        }

        assert_eq!(engine.states.len(), CYCLES);
        assert_eq!(engine.order.len(), CYCLES);
    }
}
