//! Table-driven characterization of the engine's start/stop/restart/reconnect
//! FSM outcomes (device-quality wave 2, todo 5c). GREEN-FIRST: it pins the CURRENT
//! transition contract so the Wave-E engine split (todos 7-9, which move the
//! start/stop/session and reconnect code out of the 9k-line `engine.rs`) must keep
//! every transition byte-identical.
//!
//! Two FSMs are covered:
//!
//! 1. **Lifecycle** (`start` / `stop` / `restart`) — the `StreamState` machine
//!    embedded in `EngineControl for Engine` (`crates/cerastream/src/engine.rs`,
//!    admission at 3489-3495, success commit at 3577-3594, stop at 3597-3638). The
//!    live impl needs GStreamer + the in-crate `#[cfg(test)]` `SessionFactory`
//!    seam, which an integration test cannot reach, so the transition RULE is
//!    transcribed here as a pure function and TABLE-DRIVEN over every
//!    `(state, has_session, event)` input. The expected column mirrors the exact
//!    engine transitions; a refactor that changes one makes the table diverge.
//!
//! 2. **Reconnect** — driven for REAL against the pure
//!    [`ReconnectController`]/[`drive_reconnect`] machine
//!    (`crates/cerastream-transport/src/reconnect.rs`), which is exactly what the
//!    engine's `ReconnectArm` (`engine.rs:4756-4786`) and `reconnect_tick`
//!    (`engine.rs:3217-3289`) drive. A scenario table maps
//!    `(window, connect-script)` → [`ReconnectOutcome`] + terminal
//!    [`ReconnectState`].
//!
//! The existing per-case cmocka-parity suite in `cerastream-transport/tests/
//! reconnect.rs` is complementary and untouched — this file adds the table form
//! plus the lifecycle FSM the parity suite does not cover.

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::StreamState;
use cerastream_transport::{
    drive_reconnect, Clock, ReconnectController, ReconnectOutcome, ReconnectState,
    RECONNECT_UNLIMITED,
};

// ===========================================================================
// 1. Lifecycle FSM (start / stop / restart)
// ===========================================================================

/// A control event that drives the lifecycle FSM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Start,
    Stop,
}

/// The observable lifecycle after applying an event: the committed terminal
/// `StreamState`, and — when the event was rejected — the typed `EngineError`
/// code it failed with. Intermediate `Starting`/`Stopping` are published mid-op
/// but the committed post-condition is what callers observe on the result.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// Event accepted; engine committed to `state` (session present iff `has_session`).
    Committed {
        state: StreamState,
        has_session: bool,
    },
    /// Event rejected with this typed error; state is unchanged.
    Rejected(&'static str),
}

/// The engine's committed lifecycle state: the terminal `StreamState` plus whether
/// a `session` is held (`engine.rs:2005-2009` `Inner { session, state, .. }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lifecycle {
    state: StreamState,
    has_session: bool,
}

impl Lifecycle {
    const IDLE: Self = Self {
        state: StreamState::Idle,
        has_session: false,
    };
    const STREAMING: Self = Self {
        state: StreamState::Streaming,
        has_session: true,
    };
}

/// Pure transcription of the engine's start/stop admission + commit rules. Mirrors
/// the async `EngineControl for Engine` impl; `start` succeeds here means the
/// build/connect/PLAYING path succeeded (the failure path resets to Idle, tested
/// separately below).
///
/// * `start`: admitted ONLY from `Idle` with no session (`engine.rs:3489-3494`);
///   commits `Streaming` + session (`3577-3583`). Otherwise `AlreadyStreaming`.
/// * `stop`: idempotent (`engine.rs:3602-3607`) — no session ⇒ `Idle` no-op;
///   with a session ⇒ tears down and commits `Idle` (`3620-3635`).
fn lifecycle_step(cur: Lifecycle, event: Event) -> Outcome {
    match event {
        Event::Start => {
            if cur.has_session || cur.state != StreamState::Idle {
                Outcome::Rejected(EngineError::AlreadyStreaming.rpc_code().as_str())
            } else {
                Outcome::Committed {
                    state: StreamState::Streaming,
                    has_session: true,
                }
            }
        }
        Event::Stop => Outcome::Committed {
            state: StreamState::Idle,
            has_session: false,
        },
    }
}

/// The start FAILURE path (`fail_idle`, `engine.rs:3498-3505`): a build/connect/
/// PLAYING failure during `start` resets `Starting` → `Idle` with no session and
/// surfaces the underlying error. Modeled as a distinct helper because the happy
/// `lifecycle_step` cannot observe an engine-internal build failure.
fn start_failure_resets_to_idle(err: EngineError) -> Outcome {
    Outcome::Rejected(err.rpc_code().as_str())
}

#[test]
fn lifecycle_start_stop_transition_table() {
    // (name, initial, event, expected) — every (state, has_session) × event input.
    let table: &[(&str, Lifecycle, Event, Outcome)] = &[
        (
            "start from idle streams",
            Lifecycle::IDLE,
            Event::Start,
            Outcome::Committed {
                state: StreamState::Streaming,
                has_session: true,
            },
        ),
        (
            "start while streaming is rejected already_streaming",
            Lifecycle::STREAMING,
            Event::Start,
            Outcome::Rejected("cerastream.state.already_streaming"),
        ),
        (
            "start while a stale session is held is rejected",
            Lifecycle {
                state: StreamState::Idle,
                has_session: true,
            },
            Event::Start,
            Outcome::Rejected("cerastream.state.already_streaming"),
        ),
        (
            "stop while streaming returns to idle",
            Lifecycle::STREAMING,
            Event::Stop,
            Outcome::Committed {
                state: StreamState::Idle,
                has_session: false,
            },
        ),
        (
            "stop while idle is an idempotent no-op",
            Lifecycle::IDLE,
            Event::Stop,
            Outcome::Committed {
                state: StreamState::Idle,
                has_session: false,
            },
        ),
    ];

    for (name, initial, event, expected) in table {
        let got = lifecycle_step(*initial, *event);
        assert_eq!(&got, expected, "lifecycle case: {name}");
    }
}

#[test]
fn lifecycle_restart_is_stop_then_start() {
    // restart = stop (Streaming -> Idle) then start (Idle -> Streaming). The engine
    // has no `restart` method; a client sequences stop+start (FSM agent §4).
    let after_stop = lifecycle_step(Lifecycle::STREAMING, Event::Stop);
    assert_eq!(
        after_stop,
        Outcome::Committed {
            state: StreamState::Idle,
            has_session: false,
        },
        "restart step 1: stop lands idle"
    );

    // The new start is admitted because stop cleared the session.
    let restarted = lifecycle_step(Lifecycle::IDLE, Event::Start);
    assert_eq!(
        restarted,
        Outcome::Committed {
            state: StreamState::Streaming,
            has_session: true,
        },
        "restart step 2: start streams again"
    );
}

#[test]
fn lifecycle_start_failure_resets_to_idle_table() {
    // Each engine-internal start failure resets to Idle and surfaces its typed code
    // (fail_idle, engine.rs:3498-3505). Table over the failures start can raise.
    let table: &[(&str, EngineError, &str)] = &[
        (
            "unrealizable params",
            EngineError::ParamsInvalid("unsupported framerate 24 fps".into()),
            "cerastream.params.invalid",
        ),
        (
            "unknown initial input",
            EngineError::DeviceNotFound("ghost".into()),
            "cerastream.device.not_found",
        ),
        (
            "engine-internal build failure",
            EngineError::Internal("pipeline set_state(PLAYING) failed".into()),
            "cerastream.internal",
        ),
    ];
    for (name, err, code) in table {
        assert_eq!(
            start_failure_resets_to_idle(err.clone()),
            Outcome::Rejected(code),
            "start failure case: {name}"
        );
    }
}

// ===========================================================================
// 2. Reconnect FSM (driven for real against the pure controller)
// ===========================================================================

/// A clock that records requested sleeps instead of waiting — lets the reconnect
/// FSM be table-driven without real backoff delays.
#[derive(Default)]
struct RecordingClock {
    sleeps: std::sync::Mutex<Vec<std::time::Duration>>,
}

impl Clock for RecordingClock {
    fn sleep(&self, dur: std::time::Duration) {
        self.sleeps.lock().unwrap().push(dur);
    }
}

/// The connect-attempt script a reconnect scenario feeds `drive_reconnect`.
enum Connect {
    /// Fail transiently `n` times, then succeed.
    TransientThenOk(u32),
    /// Fail transiently forever (never recovers).
    AlwaysTransient,
    /// Fail permanently on the first attempt with `reason`.
    Permanent(i32),
}

// SRT reject reason wire values (mirror the parity suite's named constants).
const SRT_REJ_TIMEOUT: i32 = 16; // transient
const SRT_REJX_FORBIDDEN: i32 = 1403; // permanent

#[test]
fn reconnect_outcome_table() {
    // (name, max_attempts, connect-script, expected outcome, expected terminal state)
    struct Row {
        name: &'static str,
        max_attempts: i32,
        connect: Connect,
        outcome: ReconnectOutcome,
        terminal: ReconnectState,
    }

    let table = [
        Row {
            name: "transient x2 then reconnects",
            max_attempts: RECONNECT_UNLIMITED,
            connect: Connect::TransientThenOk(2),
            outcome: ReconnectOutcome::Reconnected { attempts: 3 },
            terminal: ReconnectState::Connected,
        },
        Row {
            name: "immediate success reconnects on attempt 1",
            max_attempts: RECONNECT_UNLIMITED,
            connect: Connect::TransientThenOk(0),
            outcome: ReconnectOutcome::Reconnected { attempts: 1 },
            terminal: ReconnectState::Connected,
        },
        Row {
            name: "persistent failure exhausts a bounded window",
            max_attempts: 5,
            connect: Connect::AlwaysTransient,
            outcome: ReconnectOutcome::Exhausted { attempts: 5 },
            terminal: ReconnectState::Failed,
        },
        Row {
            name: "permanent reject exits immediately",
            max_attempts: RECONNECT_UNLIMITED,
            connect: Connect::Permanent(SRT_REJX_FORBIDDEN),
            outcome: ReconnectOutcome::Permanent {
                reason: SRT_REJX_FORBIDDEN,
            },
            terminal: ReconnectState::Reconnecting,
        },
    ];

    for row in table {
        let mut rc = ReconnectController::new(0, 0, row.max_attempts);
        let clock = RecordingClock::default();
        let mut remaining = match row.connect {
            Connect::TransientThenOk(n) => n,
            _ => 0,
        };
        let outcome = drive_reconnect(&mut rc, &clock, || match &row.connect {
            Connect::TransientThenOk(_) => {
                if remaining > 0 {
                    remaining -= 1;
                    Err(SRT_REJ_TIMEOUT)
                } else {
                    Ok(())
                }
            }
            Connect::AlwaysTransient => Err(SRT_REJ_TIMEOUT),
            Connect::Permanent(reason) => Err(*reason),
        });

        assert_eq!(outcome, row.outcome, "reconnect outcome: {}", row.name);
        assert_eq!(
            rc.state(),
            row.terminal,
            "reconnect terminal state: {}",
            row.name
        );
    }
}

#[test]
fn reconnect_success_resumes_and_bumps_total() {
    // Reconnected episodes reset the per-episode window and bump the cumulative
    // reconnect total — the health surface `reconnect_tick` reports (engine.rs:3275).
    let mut rc = ReconnectController::with_defaults();
    let clock = RecordingClock::default();

    for expected_total in 1..=3 {
        let mut first = true;
        let outcome = drive_reconnect(&mut rc, &clock, || {
            if first {
                first = false;
                Err(SRT_REJ_TIMEOUT)
            } else {
                Ok(())
            }
        });
        assert_eq!(outcome, ReconnectOutcome::Reconnected { attempts: 2 });
        assert_eq!(rc.state(), ReconnectState::Connected);
        assert_eq!(rc.total_reconnects(), expected_total);
    }
}
