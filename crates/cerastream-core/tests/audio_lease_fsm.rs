//! ADR-0007 audio meter-lease FSM — the blocking table tests.
//!
//! Three NAMED blocking tests (`handle_closed_but_ack_lost`,
//! `late_ack_after_timeout_ignored`, `failed_reacquisition_parks_unavailable`)
//! plus the three QA scenarios, each asserting the full transition trace. The FSM
//! is pure and unwired; these drive it with synthetic acks (no GStreamer).

use cerastream_core::preview::audio_lease::{
    AudioLeaseMachine, LeaseAction, LeaseInput, LeaseState, MeterSource, StartFailure,
};

/// Drive one input and return the emitted actions (panicking on a typed error so
/// an unexpected `InvalidTransition` fails loudly).
fn step(m: &mut AudioLeaseMachine, input: LeaseInput) -> Vec<LeaseAction> {
    m.step(input).expect("transition must be accepted")
}

// ---------------------------------------------------------------------------
// Named blocking test 1: the handle closed but its release ack was lost.
// The timeout cannot be read as "released" (that would be a time-based
// inference); ownership is re-confirmed, and when it cannot be confirmed the
// device parks `Unavailable` — never a bare revert to IdleMeter.
// ---------------------------------------------------------------------------
#[test]
fn handle_closed_but_ack_lost() {
    let mut m = AudioLeaseMachine::new();
    let mut trace = vec![m.state()];

    // Stream start begins the sidecar release under lease generation 1.
    step(&mut m, LeaseInput::StreamStartRequested);
    trace.push(m.state());
    let gen_release = m.generation();

    // The sidecar actually closed the handle, but its ack never arrives. The
    // bounded release timer fires instead.
    let acts = step(&mut m, LeaseInput::Timeout);
    trace.push(m.state());
    assert!(
        acts.contains(&LeaseAction::FailStart(StartFailure::DeviceBusy)),
        "a release timeout without ack fails the start typed device_busy"
    );

    // The lost ack now arrives late — it belongs to a superseded generation and
    // MUST be fenced (it must NOT be read as a fresh release that lets streaming
    // proceed).
    let ignored = step(
        &mut m,
        LeaseInput::SidecarReleaseAck {
            generation: gen_release,
        },
    );
    assert!(ignored.is_empty(), "the lost ack is stale and ignored");
    assert_eq!(
        m.state(),
        LeaseState::Reacquiring,
        "the stale ack does not advance the machine"
    );

    // Ownership cannot be confirmed (the reacquire also times out) ⇒ parked.
    step(&mut m, LeaseInput::Timeout);
    trace.push(m.state());

    assert_eq!(
        trace,
        vec![
            LeaseState::IdleMeter,
            LeaseState::Releasing,
            LeaseState::Reacquiring,
            LeaseState::Unavailable,
        ],
        "handle-closed-but-ack-lost parks Unavailable, never reverts to IdleMeter"
    );
    assert_eq!(m.state(), LeaseState::Unavailable);
}

// ---------------------------------------------------------------------------
// Named blocking test 2: a late ack after the timeout is ignored (gen fence).
// ---------------------------------------------------------------------------
#[test]
fn late_ack_after_timeout_ignored() {
    let mut m = AudioLeaseMachine::new();
    step(&mut m, LeaseInput::StreamStartRequested);
    let stale_gen = m.generation();
    assert_eq!(m.state(), LeaseState::Releasing);

    // Release times out → we move on (new generation) to reconfirm ownership.
    step(&mut m, LeaseInput::Timeout);
    assert_eq!(m.state(), LeaseState::Reacquiring);
    let live_gen = m.generation();
    assert_ne!(
        stale_gen, live_gen,
        "the abandoned attempt bumped the generation"
    );

    // The late release ack from the OLD generation is fenced: no actions, no
    // state change.
    let ignored = step(
        &mut m,
        LeaseInput::SidecarReleaseAck {
            generation: stale_gen,
        },
    );
    assert!(
        ignored.is_empty(),
        "a late ack from a prior generation is ignored"
    );
    assert_eq!(m.state(), LeaseState::Reacquiring);
    assert_eq!(
        m.generation(),
        live_gen,
        "the fenced ack did not touch the generation"
    );

    // The CURRENT-generation confirmation still acts (proves the fence keys on
    // generation, not on blanket rejection).
    let acts = step(
        &mut m,
        LeaseInput::SidecarOwnershipConfirmed {
            generation: live_gen,
        },
    );
    assert_eq!(acts, vec![LeaseAction::Meter(MeterSource::Sidecar)]);
    assert_eq!(m.state(), LeaseState::IdleMeter);
}

// ---------------------------------------------------------------------------
// Named blocking test 3: a failed sidecar reacquisition parks Unavailable.
// ---------------------------------------------------------------------------
#[test]
fn failed_reacquisition_parks_unavailable() {
    let mut m = AudioLeaseMachine::new();
    let mut trace = vec![m.state()];

    // IdleMeter → Releasing → Acquiring → Active.
    step(&mut m, LeaseInput::StreamStartRequested);
    trace.push(m.state());
    let g = m.generation();
    step(&mut m, LeaseInput::SidecarReleaseAck { generation: g });
    trace.push(m.state());
    let g = m.generation();
    step(&mut m, LeaseInput::StreamingStarted { generation: g });
    trace.push(m.state());
    assert_eq!(m.state(), LeaseState::Active);

    // Stop → Restoring → (streaming released) → Reacquiring.
    step(&mut m, LeaseInput::StreamStopRequested);
    trace.push(m.state());
    let g = m.generation();
    let acts = step(&mut m, LeaseInput::StreamingReleaseAck { generation: g });
    trace.push(m.state());
    assert_eq!(m.state(), LeaseState::Reacquiring);
    let reopen_gen = m.generation();
    assert!(
        acts.contains(&LeaseAction::ReopenSidecar {
            generation: reopen_gen
        }),
        "Reacquiring commands a sidecar reopen"
    );

    // The reopen FAILS ⇒ parked Unavailable (a single, defined terminal).
    let acts = step(
        &mut m,
        LeaseInput::SidecarReopenFailed {
            generation: reopen_gen,
        },
    );
    trace.push(m.state());
    assert_eq!(acts, vec![LeaseAction::ParkUnavailable]);
    assert_eq!(m.state(), LeaseState::Unavailable);

    assert_eq!(
        trace,
        vec![
            LeaseState::IdleMeter,
            LeaseState::Releasing,
            LeaseState::Acquiring,
            LeaseState::Active,
            LeaseState::Restoring,
            LeaseState::Reacquiring,
            LeaseState::Unavailable,
        ],
    );
}

// ---------------------------------------------------------------------------
// QA scenario (i): streaming-start during Releasing with the ack arriving in
// time ⇒ Active, and the device is opened exactly once (no double-open).
// ---------------------------------------------------------------------------
#[test]
fn qa_streaming_start_with_timely_ack_reaches_active_single_open() {
    let mut m = AudioLeaseMachine::new();
    let mut trace = vec![m.state()];
    let mut all_actions: Vec<LeaseAction> = Vec::new();

    let acts = step(&mut m, LeaseInput::StreamStartRequested);
    trace.push(m.state());
    let release_gen = m.generation();
    assert!(acts.contains(&LeaseAction::ReleaseSidecar {
        generation: release_gen
    }));
    all_actions.extend(acts);

    let acts = step(
        &mut m,
        LeaseInput::SidecarReleaseAck {
            generation: release_gen,
        },
    );
    trace.push(m.state());
    let start_gen = m.generation();
    assert_eq!(
        acts,
        vec![LeaseAction::StartStreaming {
            generation: start_gen
        }]
    );
    all_actions.extend(acts);

    let acts = step(
        &mut m,
        LeaseInput::StreamingStarted {
            generation: start_gen,
        },
    );
    trace.push(m.state());
    assert_eq!(acts, vec![LeaseAction::Meter(MeterSource::StreamingLeg)]);
    all_actions.extend(acts);

    assert_eq!(
        trace,
        vec![
            LeaseState::IdleMeter,
            LeaseState::Releasing,
            LeaseState::Acquiring,
            LeaseState::Active,
        ],
    );

    // Single-open invariant: the sidecar was released exactly once, streaming
    // started exactly once, and the device was never reopened along the way.
    let releases = all_actions
        .iter()
        .filter(|a| matches!(a, LeaseAction::ReleaseSidecar { .. }))
        .count();
    let starts = all_actions
        .iter()
        .filter(|a| matches!(a, LeaseAction::StartStreaming { .. }))
        .count();
    let reopens = all_actions
        .iter()
        .filter(|a| matches!(a, LeaseAction::ReopenSidecar { .. }))
        .count();
    assert_eq!(
        (releases, starts, reopens),
        (1, 1, 0),
        "exactly one handoff, no double-open"
    );
}

// ---------------------------------------------------------------------------
// QA scenario (ii): the release ack never arrives ⇒ typed device_busy start
// failure; IdleMeter re-entry happens ONLY on a fresh positive confirmation —
// otherwise the FSM parks Unavailable (never a bare revert to IdleMeter).
// ---------------------------------------------------------------------------
#[test]
fn qa_ack_never_arrives_device_busy_then_confirmation_gated_reentry() {
    let mut base = AudioLeaseMachine::new();
    step(&mut base, LeaseInput::StreamStartRequested);
    assert_eq!(base.state(), LeaseState::Releasing);

    // The ack never arrives → the release timer fires → typed device_busy.
    let acts = step(&mut base, LeaseInput::Timeout);
    assert!(
        acts.contains(&LeaseAction::FailStart(StartFailure::DeviceBusy)),
        "no release ack ⇒ typed audio.device_busy start failure"
    );
    assert_eq!(
        StartFailure::DeviceBusy.as_str(),
        "audio.device_busy",
        "the wire code is stable"
    );
    assert_eq!(
        base.state(),
        LeaseState::Reacquiring,
        "the FSM does NOT bare-revert to IdleMeter after the failure"
    );
    let reacquire_gen = base.generation();

    // Branch A — confirmation never comes: the reacquire timer fires ⇒ parked
    // Unavailable (NOT IdleMeter).
    {
        let mut m = base.clone();
        let acts = step(&mut m, LeaseInput::Timeout);
        assert_eq!(acts, vec![LeaseAction::ParkUnavailable]);
        assert_eq!(
            m.state(),
            LeaseState::Unavailable,
            "no confirmation ⇒ parked Unavailable, never IdleMeter"
        );
    }

    // Branch B — a fresh positive ownership confirmation arrives: ONLY now may
    // the FSM re-enter IdleMeter.
    {
        let mut m = base.clone();
        let acts = step(
            &mut m,
            LeaseInput::SidecarOwnershipConfirmed {
                generation: reacquire_gen,
            },
        );
        assert_eq!(acts, vec![LeaseAction::Meter(MeterSource::Sidecar)]);
        assert_eq!(
            m.state(),
            LeaseState::IdleMeter,
            "IdleMeter re-entry is gated on a positive confirmation"
        );
    }
}

// ---------------------------------------------------------------------------
// QA scenario (iii): a stale ack from generation N-1, after a new lease N has
// begun, is ignored (state unchanged); the current-generation ack still acts.
// ---------------------------------------------------------------------------
#[test]
fn qa_stale_ack_from_prior_generation_ignored_after_new_lease() {
    let mut m = AudioLeaseMachine::new();
    let mut trace = vec![m.state()];

    // Lease 1: start, release, then cancel-after-ack returns via Reacquiring.
    step(&mut m, LeaseInput::StreamStartRequested);
    trace.push(m.state());
    let g = m.generation();
    step(&mut m, LeaseInput::SidecarReleaseAck { generation: g });
    trace.push(m.state());
    step(&mut m, LeaseInput::Cancel);
    trace.push(m.state());
    let g = m.generation();
    step(
        &mut m,
        LeaseInput::SidecarOwnershipConfirmed { generation: g },
    );
    trace.push(m.state());
    assert_eq!(m.state(), LeaseState::IdleMeter);

    // A brand-new lease N begins.
    step(&mut m, LeaseInput::StreamStartRequested);
    trace.push(m.state());
    let lease_n_gen = m.generation();
    let prior_gen = lease_n_gen - 1;

    // A stale ack from generation N-1 arrives ⇒ ignored, state unchanged.
    let ignored = step(
        &mut m,
        LeaseInput::SidecarReleaseAck {
            generation: prior_gen,
        },
    );
    assert!(
        ignored.is_empty(),
        "stale ack from generation N-1 is ignored"
    );
    assert_eq!(
        m.state(),
        LeaseState::Releasing,
        "the stale ack did not advance lease N"
    );
    assert_eq!(
        m.generation(),
        lease_n_gen,
        "the stale ack did not touch the generation"
    );

    // The current-generation ack DOES act, proving the fence is generation-keyed.
    step(
        &mut m,
        LeaseInput::SidecarReleaseAck {
            generation: lease_n_gen,
        },
    );
    trace.push(m.state());
    assert_eq!(m.state(), LeaseState::Acquiring);

    assert_eq!(
        trace,
        vec![
            LeaseState::IdleMeter,   // start
            LeaseState::Releasing,   // lease 1 start
            LeaseState::Acquiring,   // lease 1 released
            LeaseState::Reacquiring, // lease 1 cancelled after ack
            LeaseState::IdleMeter,   // lease 1 ownership reconfirmed
            LeaseState::Releasing,   // lease N start
            LeaseState::Acquiring,   // lease N released (after the stale ack was ignored)
        ],
    );
}
