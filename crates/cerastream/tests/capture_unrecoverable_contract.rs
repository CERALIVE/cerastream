//! The core→wire contract for `capture_unrecoverable` (Task 41).
//!
//! `cerastream-core` owns the recovery *outcome* ([`NodeLossOutcome`]) and
//! `cerastream-ipc` owns the *wire reason* ([`CaptureUnrecoverableReason`]); the
//! two crates cannot see each other, so nothing forces them to agree. This
//! binary crate depends on both and is the only place the mapping can be pinned.
//!
//! Nothing publishes this event yet — the IPC/binding schema addition rides the
//! next binding publish. The mapping is pinned here so that publish cannot get it
//! wrong, and so a new `NodeLossOutcome` variant fails to compile until someone
//! decides what an operator should be told about it.

use cerastream_core::sources::NodeLossOutcome;
use cerastream_ipc::error::CaptureUnrecoverableReason as Reason;

/// The single source of truth for how an engine-side outcome is reported.
/// `None` means "not a failure" — nothing is surfaced to the operator.
///
/// The `match` is exhaustive on purpose: adding a variant to `NodeLossOutcome`
/// breaks this build rather than silently defaulting to a wrong reason.
fn wire_reason(outcome: NodeLossOutcome) -> Option<Reason> {
    match outcome {
        NodeLossOutcome::Recovered => None,
        NodeLossOutcome::ReprobeDisabled => Some(Reason::NodeAbsentReprobeDisabled),
        NodeLossOutcome::NoReenumeration => Some(Reason::ReprobeNoReenumeration),
        NodeLossOutcome::IdentityChanged => Some(Reason::ReprobeIdentityChanged),
        NodeLossOutcome::NodeStillAbsent => Some(Reason::ReprobeNodeStillAbsent),
        NodeLossOutcome::ReprobeUnavailable => Some(Reason::ReprobeUnavailable),
    }
}

#[test]
fn only_a_recovered_device_stays_silent() {
    assert_eq!(wire_reason(NodeLossOutcome::Recovered), None);
    for outcome in [
        NodeLossOutcome::ReprobeDisabled,
        NodeLossOutcome::NoReenumeration,
        NodeLossOutcome::IdentityChanged,
        NodeLossOutcome::NodeStillAbsent,
        NodeLossOutcome::ReprobeUnavailable,
    ] {
        assert!(
            wire_reason(outcome).is_some(),
            "{outcome:?} is a failure and must reach the operator, not be swallowed"
        );
    }
}

#[test]
fn every_failure_outcome_maps_to_a_distinct_reason() {
    let reasons: Vec<Reason> = [
        NodeLossOutcome::ReprobeDisabled,
        NodeLossOutcome::NoReenumeration,
        NodeLossOutcome::IdentityChanged,
        NodeLossOutcome::NodeStillAbsent,
        NodeLossOutcome::ReprobeUnavailable,
    ]
    .into_iter()
    .filter_map(wire_reason)
    .collect();

    let mut unique = reasons.clone();
    unique.sort_by_key(|r| r.as_str());
    unique.dedup_by_key(|r| r.as_str());
    assert_eq!(
        unique.len(),
        reasons.len(),
        "two outcomes collapsed onto one reason, losing diagnostic detail: {reasons:?}"
    );
    assert_eq!(
        reasons.len(),
        Reason::ALL.len(),
        "the wire enum has a reason no engine outcome produces (or vice versa)"
    );
}

/// The disabled path is the one that ships: the re-probe is default-off until a
/// real-state recovery is proven on hardware, so this is the reason an operator
/// will actually receive today. It must be a distinct, honest reason rather than
/// a generic failure.
#[test]
fn the_default_off_path_reports_that_recovery_was_not_attempted() {
    assert_eq!(
        wire_reason(NodeLossOutcome::ReprobeDisabled),
        Some(Reason::NodeAbsentReprobeDisabled)
    );
    assert_eq!(
        Reason::NodeAbsentReprobeDisabled.as_str(),
        "node_absent_reprobe_disabled"
    );
}
