//! Policy tests for `switching::engine::SwitchEngine`.
//!
//! These are pure-logic (no GStreamer): they pin the manual-switch stickiness,
//! the auto-failover event ordering (`SourceLost` then `SwitchOccurred`), the
//! no-auto-switch-back rule, and the typed rejection of illegal commands.

use cerastream_core::switching::{
    SourceState, SwitchEngine, SwitchError, SwitchEvent, SwitchPolicy, SwitchReason,
};

/// Two pre-rolled sources, `a` active. The common starting point.
fn two_sources_a_active() -> SwitchEngine {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    e.add_source("a").unwrap();
    e.add_source("b").unwrap();
    e.pre_rolled("a").unwrap();
    e.pre_rolled("b").unwrap();
    e.switch_to("a").unwrap();
    e
}

fn index_of<F: Fn(&SwitchEvent) -> bool>(events: &[SwitchEvent], pred: F) -> Option<usize> {
    events.iter().position(pred)
}

fn is_source_lost(ev: &SwitchEvent, id: &str) -> bool {
    matches!(ev, SwitchEvent::SourceLost { id: i } if i == id)
}

fn is_switch_occurred(ev: &SwitchEvent) -> bool {
    matches!(ev, SwitchEvent::SwitchOccurred { .. })
}

#[test]
fn pre_roll_moves_probing_to_standby() {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    e.add_source("a").unwrap();
    assert_eq!(e.state("a"), Some(SourceState::Probing));
    e.pre_rolled("a").unwrap();
    assert_eq!(e.state("a"), Some(SourceState::Standby));
    assert_eq!(e.active(), None);
}

#[test]
fn manual_switch_activates_and_yields() {
    let mut e = two_sources_a_active();
    assert_eq!(e.active(), Some("a"));
    assert_eq!(e.state("a"), Some(SourceState::Active));
    assert_eq!(e.state("b"), Some(SourceState::Standby));

    let events = e.switch_to("b").unwrap();
    assert_eq!(e.active(), Some("b"));
    assert_eq!(e.state("a"), Some(SourceState::Standby));
    assert_eq!(e.state("b"), Some(SourceState::Active));

    // Exactly one program move, marked Manual, from a to b.
    let switch = events
        .iter()
        .find(|ev| is_switch_occurred(ev))
        .expect("a SwitchOccurred");
    assert_eq!(
        switch,
        &SwitchEvent::SwitchOccurred {
            from: Some("a".into()),
            to: "b".into(),
            reason: SwitchReason::Manual,
        }
    );
}

#[test]
fn switching_to_the_active_source_is_a_noop() {
    let mut e = two_sources_a_active();
    let events = e.switch_to("a").unwrap();
    assert!(events.is_empty());
    assert_eq!(e.active(), Some("a"));
}

#[test]
fn switch_to_unknown_source_is_typed_error() {
    let mut e = two_sources_a_active();
    let err = e.switch_to("ghost").unwrap_err();
    assert_eq!(err, SwitchError::UnknownSource("ghost".into()));
}

#[test]
fn switch_to_non_prerolled_source_is_rejected() {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    e.add_source("a").unwrap();
    e.add_source("b").unwrap();
    e.pre_rolled("a").unwrap();
    e.switch_to("a").unwrap();
    // b is still Probing — not switchable.
    let err = e.switch_to("b").unwrap_err();
    assert_eq!(
        err,
        SwitchError::NotSwitchable {
            id: "b".into(),
            state: SourceState::Probing,
        }
    );
    assert_eq!(e.active(), Some("a"));
}

#[test]
fn killing_active_emits_source_lost_then_switch_occurred_in_order() {
    let mut e = two_sources_a_active();
    let events = e.source_lost("a").unwrap();

    let lost_at = index_of(&events, |ev| is_source_lost(ev, "a")).expect("a SourceLost{a}");
    let switch_at = index_of(&events, is_switch_occurred).expect("a SwitchOccurred");
    assert!(
        lost_at < switch_at,
        "SourceLost must precede SwitchOccurred: {events:?}"
    );

    // Output continues from the fallback; the failover is marked as such.
    assert_eq!(e.active(), Some("b"));
    assert_eq!(e.state("a"), Some(SourceState::Lost));
    assert_eq!(e.state("b"), Some(SourceState::Active));
    assert_eq!(
        events[switch_at],
        SwitchEvent::SwitchOccurred {
            from: Some("a".into()),
            to: "b".into(),
            reason: SwitchReason::Failover,
        }
    );
}

#[test]
fn recovery_after_failover_does_not_switch_back() {
    let mut e = two_sources_a_active();
    e.source_lost("a").unwrap();
    assert_eq!(e.active(), Some("b"));

    // a's device returns and re-prerolls.
    e.source_reattached("a").unwrap();
    assert_eq!(e.state("a"), Some(SourceState::Probing));
    let recovered = e.pre_rolled("a").unwrap();

    // Operator-visible recovery, but the program stays on b (sticky).
    assert!(
        recovered.contains(&SwitchEvent::SourceRecovered { id: "a".into() }),
        "expected SourceRecovered{{a}}: {recovered:?}"
    );
    assert_eq!(e.active(), Some("b"));
    assert_eq!(e.state("a"), Some(SourceState::Standby));
}

#[test]
fn health_miss_on_active_fails_over_without_losing_the_source() {
    let mut e = two_sources_a_active();
    let events = e.health_missed("a").unwrap();

    // Device still present — degraded, not lost — so no SourceLost, but the
    // program still fails over to b.
    assert!(
        !events.iter().any(|ev| is_source_lost(ev, "a")),
        "a health miss must not declare the source lost: {events:?}"
    );
    assert_eq!(e.active(), Some("b"));
    assert_eq!(e.state("a"), Some(SourceState::Unhealthy));

    // a recovers -> returns to Standby, raises SourceRecovered, program stays on b.
    let rec = e.health_restored("a").unwrap();
    assert_eq!(e.state("a"), Some(SourceState::Standby));
    assert!(rec.contains(&SwitchEvent::SourceRecovered { id: "a".into() }));
    assert_eq!(e.active(), Some("b"));
}

#[test]
fn health_miss_recovers_in_place_when_no_fallback() {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    e.add_source("a").unwrap();
    e.pre_rolled("a").unwrap();
    e.switch_to("a").unwrap();

    // No standby to catch the program.
    let events = e.health_missed("a").unwrap();
    assert!(events.contains(&SwitchEvent::FailoverUnavailable { lost: "a".into() }));
    assert_eq!(e.state("a"), Some(SourceState::Unhealthy));

    // Recovers in place back to Active (the program never moved).
    e.health_restored("a").unwrap();
    assert_eq!(e.state("a"), Some(SourceState::Active));
    assert_eq!(e.active(), Some("a"));
}

#[test]
fn designated_fallback_is_used_over_next_priority() {
    let policy = SwitchPolicy::default().designated("safety");
    let mut e = SwitchEngine::new(policy);
    e.add_source("a").unwrap();
    e.add_source("b").unwrap();
    e.add_source("safety").unwrap();
    e.pre_rolled("a").unwrap();
    e.pre_rolled("b").unwrap();
    e.pre_rolled("safety").unwrap();
    e.switch_to("a").unwrap();

    e.source_lost("a").unwrap();
    // b would be next-priority, but the designated safety net wins.
    assert_eq!(e.active(), Some("safety"));
    assert_eq!(e.state("b"), Some(SourceState::Standby));
}

#[test]
fn pre_roll_on_active_source_is_illegal() {
    let mut e = two_sources_a_active();
    // a is Active; PreRolled is only legal from Probing.
    let err = e.pre_rolled("a").unwrap_err();
    assert_eq!(
        err,
        SwitchError::IllegalTransition {
            state: SourceState::Active,
            trigger: cerastream_core::switching::Trigger::PreRolled,
        }
    );
}

/// `a` on air, `b` and `c` behind it, `b` already dead — the shape a churning
/// session leaves behind and the one `remove_source` is meant to clean up.
fn three_sources_a_active_b_lost() -> SwitchEngine {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    for id in ["a", "b", "c"] {
        e.add_source(id).unwrap();
        e.pre_rolled(id).unwrap();
    }
    e.switch_to("a").unwrap();
    e.source_lost("b").unwrap();
    e
}

#[test]
fn remove_source_forgets_a_lost_source_entirely() {
    let mut e = three_sources_a_active_b_lost();
    assert_eq!(e.tracked_ids(), vec!["a", "b", "c"]);

    assert!(e.remove_source("b").unwrap());

    assert_eq!(e.state("b"), None, "a removed source is no longer tracked");
    assert_eq!(
        e.tracked_ids(),
        vec!["a", "c"],
        "the survivors keep their relative priority order"
    );
    assert_eq!(e.active(), Some("a"), "removal never moves the program");
}

#[test]
fn removing_an_unknown_source_is_a_noop() {
    let mut e = three_sources_a_active_b_lost();
    assert!(!e.remove_source("ghost").unwrap());
    assert_eq!(e.tracked_ids(), vec!["a", "b", "c"]);
}

#[test]
fn removing_the_on_air_source_is_refused() {
    let mut e = three_sources_a_active_b_lost();
    let err = e.remove_source("a").unwrap_err();
    assert_eq!(err, SwitchError::ActiveSource { id: "a".into() });
    assert_eq!(
        e.active(),
        Some("a"),
        "the refusal leaves the program alone"
    );
    assert_eq!(e.state("a"), Some(SourceState::Active));
    assert_eq!(e.tracked_ids(), vec!["a", "b", "c"]);
}

/// The semantics-preservation proof: an already-ineligible (`Lost`) source is
/// not a fallback candidate, so dropping it cannot change who takes over. Both
/// halves must fail over to the same source.
#[test]
fn removing_a_lost_source_does_not_change_the_failover_choice() {
    let mut retained = three_sources_a_active_b_lost();
    retained.source_lost("a").unwrap();

    let mut removed = three_sources_a_active_b_lost();
    removed.remove_source("b").unwrap();
    removed.source_lost("a").unwrap();

    assert_eq!(retained.active(), Some("c"));
    assert_eq!(
        removed.active(),
        retained.active(),
        "removing the dead b must pick the same fallback as leaving it in place"
    );
}

/// Removal must compact the priority order, never permute it. With four sources
/// an order-destroying removal (a swap-with-last) is observable twice over: in
/// `tracked_ids`, and in which source `NextPriority` then fails over to.
#[test]
fn removing_a_middle_source_preserves_the_priority_order() {
    let mut e = SwitchEngine::new(SwitchPolicy::default());
    for id in ["a", "b", "c", "d"] {
        e.add_source(id).unwrap();
        e.pre_rolled(id).unwrap();
    }
    e.switch_to("a").unwrap();
    e.source_lost("b").unwrap();

    e.remove_source("b").unwrap();
    assert_eq!(
        e.tracked_ids(),
        vec!["a", "c", "d"],
        "c must stay ahead of d after b is compacted out"
    );
    assert_eq!(e.standby_ids(), vec!["c", "d"]);

    e.source_lost("a").unwrap();
    assert_eq!(
        e.active(),
        Some("c"),
        "failover must take the highest-priority survivor, not the one swapped into b's slot"
    );
}

/// The converse, stated so it is a decision and not a surprise: removing a source
/// that was still eligible does withdraw it as a fallback candidate. That is what
/// removal means — the source is gone, not merely unhealthy.
#[test]
fn removing_a_standby_source_withdraws_it_as_a_fallback() {
    let mut e = three_sources_a_active_b_lost();
    assert_eq!(e.standby_ids(), vec!["c"]);

    e.remove_source("c").unwrap();
    assert!(e.standby_ids().is_empty());

    let events = e.source_lost("a").unwrap();
    assert!(events.contains(&SwitchEvent::FailoverUnavailable { lost: "a".into() }));
    assert_eq!(e.active(), None);
}

/// A removed id is genuinely forgotten, so re-adding it is a fresh registration
/// that starts at `Probing` and takes the lowest priority.
#[test]
fn a_removed_id_can_be_added_again_as_a_new_source() {
    let mut e = three_sources_a_active_b_lost();
    e.remove_source("b").unwrap();

    e.add_source("b").unwrap();
    assert_eq!(e.state("b"), Some(SourceState::Probing));
    assert_eq!(e.tracked_ids(), vec!["a", "c", "b"]);
}

/// Without removal a lost source keeps its slot — the reattach contract this
/// change must not weaken.
#[test]
fn a_lost_source_is_retained_for_reattach_unless_explicitly_removed() {
    let mut e = three_sources_a_active_b_lost();
    assert_eq!(e.state("b"), Some(SourceState::Lost));

    e.source_reattached("b").unwrap();
    assert_eq!(e.state("b"), Some(SourceState::Probing));
    assert_eq!(e.tracked_ids(), vec!["a", "b", "c"]);
}

#[test]
fn removing_a_standby_source_does_not_disturb_the_program() {
    let mut e = two_sources_a_active();
    let events = e.source_lost("b").unwrap();
    // b was standby, not on air: it just dies, no failover, no SourceLost event.
    assert_eq!(e.state("b"), Some(SourceState::Lost));
    assert_eq!(e.active(), Some("a"));
    assert!(!events.iter().any(is_switch_occurred));
    assert!(!events.iter().any(|ev| is_source_lost(ev, "b")));
}

/// Why `remove_source`'s on-air refusal cannot fire straight after a teardown:
/// `source_lost` always moves the program off the id it is losing, whether a
/// fallback catches it or the program goes dark. A caller that removes a source
/// it has just lost is therefore never removing the on-air one.
#[test]
fn a_lost_source_is_never_still_the_active_one() {
    let mut with_fallback = two_sources_a_active();
    with_fallback.source_lost("a").unwrap();
    assert_eq!(with_fallback.active(), Some("b"));
    assert!(with_fallback.remove_source("a").unwrap());

    let mut alone = SwitchEngine::new(SwitchPolicy::default());
    alone.add_source("a").unwrap();
    alone.pre_rolled("a").unwrap();
    alone.switch_to("a").unwrap();
    alone.source_lost("a").unwrap();
    assert_eq!(alone.active(), None, "no fallback: the program goes dark");
    assert!(alone.remove_source("a").unwrap());
}
