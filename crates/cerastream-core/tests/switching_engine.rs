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
