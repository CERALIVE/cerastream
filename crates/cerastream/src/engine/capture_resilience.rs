//! Capture-leg resilience policy (Todo 35, L6): the PURE decisions that turn a
//! set of per-leg readiness outcomes into a start plan — proceed, degrade, or
//! fail — and that reconcile the live legs against the hotplug registry for the
//! mid-stream rebind. No GStreamer here: readiness is produced by the probe seam
//! in `engine::capture` and the device presence by the `DeviceRegistry`, then fed
//! in. `docs/notes/capture-leg-resilience.md` records the policy this realizes.

/// Whether a capture leg reached PLAYING readiness during pre-flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegReadiness {
    Playable,
    SignalLess,
}

/// One discovered capture device's leg id paired with its pre-flight readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureLegOutcome {
    pub id: String,
    pub readiness: LegReadiness,
}

impl CaptureLegOutcome {
    pub(crate) fn playable(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            readiness: LegReadiness::Playable,
        }
    }

    pub(crate) fn signal_less(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            readiness: LegReadiness::SignalLess,
        }
    }
}

/// The start decision over the capture legs' readiness. `Degraded`/`Fatal` carry
/// the signal-less ids so the caller can report them and drop them from the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureStartPlan {
    /// Every capture leg is playable — splice them all (the unchanged path).
    Proceed,
    /// At least one leg is signal-less AND at least one other can play: drop the
    /// signal-less ids and keep the stream (the degraded placeholder path).
    Degraded { degraded: Vec<String> },
    /// Every capture leg is signal-less — the requested real source is
    /// unavailable, so the start fails with the typed error (only-source-missing).
    Fatal { unavailable: Vec<String> },
}

/// Decide the start plan from each capture leg's pre-flight readiness. The rule:
/// a signal-less leg is fatal ONLY when no other capture leg can play — otherwise
/// it degrades. An empty set (no capture legs, e.g. the test-pattern path)
/// proceeds. The always-present test-pattern fallback legs are NOT counted here:
/// a stream that requested a real capture must not silently become colour bars.
pub(crate) fn plan_capture_start(outcomes: &[CaptureLegOutcome]) -> CaptureStartPlan {
    let signal_less: Vec<String> = outcomes
        .iter()
        .filter(|o| o.readiness == LegReadiness::SignalLess)
        .map(|o| o.id.clone())
        .collect();
    if signal_less.is_empty() {
        return CaptureStartPlan::Proceed;
    }
    let any_playable = outcomes
        .iter()
        .any(|o| o.readiness == LegReadiness::Playable);
    if any_playable {
        CaptureStartPlan::Degraded {
            degraded: signal_less,
        }
    } else {
        CaptureStartPlan::Fatal {
            unavailable: signal_less,
        }
    }
}

/// Resolve the initial active input after a degrade dropped `degraded` legs. A
/// requested id that is still available wins; a requested id that degraded (or an
/// absent request) falls back to the first still-available leg id. `available` is
/// the ordered id list actually spliced (playable captures then the test legs).
pub(crate) fn resolve_initial_active(
    requested: Option<&str>,
    degraded: &[String],
    available: &[String],
) -> Option<String> {
    match requested {
        Some(id) if degraded.iter().any(|d| d == id) => available.first().cloned(),
        Some(id) => Some(id.to_string()),
        None => available.first().cloned(),
    }
}

/// One mid-stream reconciliation verdict: which live capture legs to tear down
/// (their device vanished) and which degraded devices to rebind-attempt (they
/// returned and still have attempt budget).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RebindActions {
    pub teardown: Vec<String>,
    pub rebind: Vec<String>,
}

/// The bounded per-device rebind attempt budget: a device that returns but fails
/// to reach readiness this many times is left degraded until the next genuine
/// hotplug add, so a device flapping on the edge of readiness cannot spin the
/// supervision loop.
pub(crate) const REBIND_ATTEMPT_BUDGET: u32 = 5;

/// Reconcile the session's capture legs against the live registry for one tick.
/// A live capture leg whose device is no longer present is torn down; a degraded
/// device that is present again and still under budget is rebind-attempted. Pure:
/// the caller performs the GStreamer teardown/re-splice and records the attempts.
pub(crate) fn reconcile_capture_legs(
    live_capture_ids: &[String],
    degraded_ids: &[String],
    present_ids: &[String],
    attempts: impl Fn(&str) -> u32,
) -> RebindActions {
    let teardown = live_capture_ids
        .iter()
        .filter(|id| !present_ids.iter().any(|p| p == *id))
        .cloned()
        .collect();
    let rebind = degraded_ids
        .iter()
        .filter(|id| present_ids.iter().any(|p| p == *id))
        .filter(|id| attempts(id) < REBIND_ATTEMPT_BUDGET)
        .cloned()
        .collect();
    RebindActions { teardown, rebind }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_playable_proceeds() {
        let outcomes = [
            CaptureLegOutcome::playable("usb0"),
            CaptureLegOutcome::playable("usb1"),
        ];
        assert_eq!(plan_capture_start(&outcomes), CaptureStartPlan::Proceed);
    }

    #[test]
    fn no_capture_legs_proceeds() {
        assert_eq!(plan_capture_start(&[]), CaptureStartPlan::Proceed);
    }

    #[test]
    fn signal_less_with_a_playable_leg_degrades() {
        // The repro: a live RØDE (usb) leg plus the signal-less HDMI leg → the
        // dead HDMI leg degrades, the stream survives on the USB leg.
        let outcomes = [
            CaptureLegOutcome::playable("usb0"),
            CaptureLegOutcome::signal_less("hdmi"),
        ];
        assert_eq!(
            plan_capture_start(&outcomes),
            CaptureStartPlan::Degraded {
                degraded: vec!["hdmi".to_string()],
            },
        );
    }

    #[test]
    fn only_source_signal_less_is_fatal() {
        // The negative case: the ONLY real source is signal-less and no other
        // capture leg can play → the typed start failure is preserved.
        let outcomes = [CaptureLegOutcome::signal_less("hdmi")];
        assert_eq!(
            plan_capture_start(&outcomes),
            CaptureStartPlan::Fatal {
                unavailable: vec!["hdmi".to_string()],
            },
        );
    }

    #[test]
    fn every_leg_signal_less_is_fatal_not_degraded() {
        let outcomes = [
            CaptureLegOutcome::signal_less("hdmi"),
            CaptureLegOutcome::signal_less("usb0"),
        ];
        assert_eq!(
            plan_capture_start(&outcomes),
            CaptureStartPlan::Fatal {
                unavailable: vec!["hdmi".to_string(), "usb0".to_string()],
            },
        );
    }

    #[test]
    fn requested_active_kept_when_still_available() {
        let available = vec!["usb0".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(
            resolve_initial_active(Some("usb0"), &["hdmi".to_string()], &available),
            Some("usb0".to_string()),
        );
    }

    #[test]
    fn degraded_requested_active_repoints_to_first_available() {
        // Requesting the signal-less HDMI still starts the stream, re-pointed to
        // the first playable leg (the board-QA "start on the signal-less leg").
        let available = vec!["usb0".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(
            resolve_initial_active(Some("hdmi"), &["hdmi".to_string()], &available),
            Some("usb0".to_string()),
        );
    }

    #[test]
    fn reconcile_flags_vanished_and_returned() {
        let actions = reconcile_capture_legs(
            &["usb0".to_string(), "hdmi".to_string()],
            &["cam2".to_string()],
            &["usb0".to_string(), "cam2".to_string()],
            |_| 0,
        );
        assert_eq!(actions.teardown, vec!["hdmi".to_string()]);
        assert_eq!(actions.rebind, vec!["cam2".to_string()]);
    }

    #[test]
    fn reconcile_stops_rebinding_past_the_budget() {
        let actions =
            reconcile_capture_legs(&[], &["cam2".to_string()], &["cam2".to_string()], |_| {
                REBIND_ATTEMPT_BUDGET
            });
        assert!(
            actions.rebind.is_empty(),
            "budget exhausted → no more attempts"
        );
    }
}
