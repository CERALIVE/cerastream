//! Full-matrix state-machine test for `switching::state`.
//!
//! Enumerates the entire `SourceState × Trigger` matrix (5 × 9 = 45 pairs) and
//! asserts, for every cell, that [`transition`] either follows the exact legal
//! edge from Diagram 3 or is rejected with a typed
//! [`SwitchError::IllegalTransition`]. The expectation is built from
//! [`LEGAL_TRANSITIONS`] (the single source of truth), so a drift in either the
//! table or the executable `transition` is caught here.

use std::collections::BTreeMap;

use cerastream_core::switching::state::{
    is_legal, transition, SourceState, SwitchError, Trigger, LEGAL_TRANSITIONS,
};

/// Build the legal lookup `(state, trigger) -> to` from the published table.
fn legal_map() -> BTreeMap<(SourceState, Trigger), SourceState> {
    let mut m = BTreeMap::new();
    for (from, trig, to) in LEGAL_TRANSITIONS {
        assert!(
            m.insert((from, trig), to).is_none(),
            "duplicate edge in LEGAL_TRANSITIONS for ({from}, {trig})"
        );
    }
    m
}

#[test]
fn legal_table_has_exactly_twelve_unique_edges() {
    // Diagram 3 has twelve edges; no duplicates, no accidental growth.
    assert_eq!(LEGAL_TRANSITIONS.len(), 12);
    assert_eq!(legal_map().len(), 12);
}

#[test]
fn full_matrix_every_cell_legal_or_typed_rejection() {
    let legal = legal_map();
    let mut legal_seen = 0usize;
    let mut illegal_seen = 0usize;

    for state in SourceState::ALL {
        for trigger in Trigger::ALL {
            let result = transition(state, trigger);
            match legal.get(&(state, trigger)) {
                // Legal cell: must reach exactly the tabled next-state.
                Some(&expected) => {
                    legal_seen += 1;
                    assert_eq!(
                        result,
                        Ok(expected),
                        "legal edge ({state}, {trigger}) must reach {expected}"
                    );
                    assert!(is_legal(state, trigger));
                }
                // Illegal cell: must be rejected with the typed error carrying
                // the offending state + trigger (no silent self-loop, no panic).
                None => {
                    illegal_seen += 1;
                    assert_eq!(
                        result,
                        Err(SwitchError::IllegalTransition { state, trigger }),
                        "illegal cell ({state}, {trigger}) must be a typed rejection"
                    );
                    assert!(!is_legal(state, trigger));
                }
            }
        }
    }

    // The matrix is fully covered: 12 legal + 33 illegal = 45 cells.
    assert_eq!(legal_seen, 12, "expected 12 legal cells");
    assert_eq!(illegal_seen, 33, "expected 33 illegal cells");
    assert_eq!(
        legal_seen + illegal_seen,
        SourceState::ALL.len() * Trigger::ALL.len()
    );
}

/// Spot-check each Diagram 3 edge by name so a reviewer can read the spec off the
/// test without decoding the table. These are redundant with the matrix sweep on
/// purpose — they pin the *intent* of each edge.
#[test]
fn named_edges_match_diagram_3() {
    use SourceState::{Active, Lost, Probing, Standby, Unhealthy};
    use Trigger::{
        Activate, GraceExpired, HealthMissed, PreRolled, Reattached, RecoverActive, RecoverStandby,
        Removed, Yield,
    };

    // PRE_ROLL
    assert_eq!(transition(Probing, PreRolled), Ok(Standby));
    assert_eq!(transition(Probing, Removed), Ok(Lost));
    // STANDBY
    assert_eq!(transition(Standby, Activate), Ok(Active));
    assert_eq!(transition(Standby, HealthMissed), Ok(Unhealthy));
    assert_eq!(transition(Standby, Removed), Ok(Lost));
    // ACTIVE
    assert_eq!(transition(Active, HealthMissed), Ok(Unhealthy));
    assert_eq!(transition(Active, Yield), Ok(Standby));
    // FAILING
    assert_eq!(transition(Unhealthy, RecoverActive), Ok(Active));
    assert_eq!(transition(Unhealthy, RecoverStandby), Ok(Standby));
    assert_eq!(transition(Unhealthy, GraceExpired), Ok(Lost));
    assert_eq!(transition(Unhealthy, Removed), Ok(Lost));
    // DEAD
    assert_eq!(transition(Lost, Reattached), Ok(Probing));
}

/// The architecture forbids a direct `ACTIVE → DEAD` edge: a yanked on-air source
/// must first fail health (`ACTIVE → FAILING`) and only then die
/// (`FAILING → DEAD`). Pin that explicitly — it is the load-bearing reason the
/// engine routes an active-source `SourceLost` through two atomic steps.
#[test]
fn active_cannot_die_directly() {
    assert_eq!(
        transition(SourceState::Active, Trigger::Removed),
        Err(SwitchError::IllegalTransition {
            state: SourceState::Active,
            trigger: Trigger::Removed,
        })
    );
    assert_eq!(
        transition(SourceState::Active, Trigger::GraceExpired),
        Err(SwitchError::IllegalTransition {
            state: SourceState::Active,
            trigger: Trigger::GraceExpired,
        })
    );
}

/// A `Lost` source only re-enters via `Reattached`; nothing else wakes it.
#[test]
fn lost_only_wakes_on_reattach() {
    for trigger in Trigger::ALL {
        let expected = if trigger == Trigger::Reattached {
            Ok(SourceState::Probing)
        } else {
            Err(SwitchError::IllegalTransition {
                state: SourceState::Lost,
                trigger,
            })
        };
        assert_eq!(transition(SourceState::Lost, trigger), expected);
    }
}

/// The typed error is self-describing: it carries the exact offending pair so the
/// IPC layer can surface a precise rejection rather than a generic failure.
#[test]
fn illegal_transition_error_is_self_describing() {
    // `Activate` is only legal from STANDBY, so it is illegal from PROBING.
    let err = transition(SourceState::Probing, Trigger::Activate).unwrap_err();
    assert_eq!(
        err,
        SwitchError::IllegalTransition {
            state: SourceState::Probing,
            trigger: Trigger::Activate,
        }
    );
    let msg = err.to_string();
    assert!(msg.contains("probing"), "message names the state: {msg}");
    assert!(msg.contains("activate"), "message names the trigger: {msg}");
}
