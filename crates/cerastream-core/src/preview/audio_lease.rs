//! Pure ALSA meter-lease ownership FSM (ADR-0007) — **design reference, unwired**.
//!
//! This module is the executable reference table for the exclusivity protocol, not
//! the shipped coordinator. The running engine implements the protocol directly in
//! `crates/cerastream/src/engine/audio_meter.rs`; its PipeWire arm bypasses these
//! exclusivity transitions while retaining the signal-truth rules classified by
//! ADR-0010. Keep this machine intact as the ALSA design oracle.
//!
//! The always-on audio meter runs an idle *sidecar* pipeline
//! (`alsasrc → level → fakesink`) so a level meter moves even while the engine is
//! idle. An ALSA capture handle opens only once, so the sidecar and the streaming
//! pipeline (which taps the program `level`, [`super::leg`]) can never hold the
//! device at the same time. This is the pure machine that arbitrates that single
//! handle with **acknowledged** handoffs — it decides *when* ownership moves,
//! never inferring a release from a timer. It mirrors the
//! [`super::webrtc::signaling`] `SignalingMachine` shape and is **not** wired to
//! any pipeline here. The state diagram, the per-transition
//! rationale, and the audio.mode matrix live in
//! `docs/adr/ADR-0007-audio-meter-lease.md`.

use std::time::Duration;

/// Bound for the sidecar to reach NULL and close its ALSA handle.
pub const RELEASE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Bound for the streaming pipeline to acquire the device and reach PLAYING.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_millis(3000);
/// Bound for the streaming pipeline to reach NULL and close its ALSA handle.
pub const RESTORE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Bound for the sidecar to (re)open the device and confirm it holds the handle.
pub const REACQUIRE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Where the meter's samples originate — the only signal that decides whether a
/// real level or an `unavailable` event is emitted (never fake levels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeterSource {
    /// The always-on idle sidecar.
    Sidecar,
    /// The streaming pipeline's audio `level` tap.
    StreamingLeg,
    /// No owner — emit `unavailable` (handoff gaps AND `audio.mode = none/silence`).
    Unavailable,
}

/// A typed start failure; the wire string is the stable IPC error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartFailure {
    /// The sidecar did not positively release within [`RELEASE_TIMEOUT`] — a
    /// timeout means *unknown*, never "released".
    DeviceBusy,
    /// The streaming pipeline failed to acquire/start after a positive release.
    StartFailed,
}

impl StartFailure {
    /// The stable IPC error code.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StartFailure::DeviceBusy => "audio.device_busy",
            StartFailure::StartFailed => "audio.start_failed",
        }
    }
}

/// The lease ownership state (diagram in ADR-0007). Stable states own the device
/// (`IdleMeter` = sidecar, `Active` = streaming leg); transient states await an
/// acknowledgement; `Unavailable` is parked with no confirmed owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    IdleMeter,
    Releasing,
    Acquiring,
    Active,
    Restoring,
    Reacquiring,
    Unavailable,
}

impl LeaseState {
    /// True for states that await an ack and therefore arm a bounded timer.
    #[must_use]
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            LeaseState::Releasing
                | LeaseState::Acquiring
                | LeaseState::Restoring
                | LeaseState::Reacquiring
        )
    }

    /// The meter source implied by a stable state; every transient/parked state
    /// has no owner and maps to [`MeterSource::Unavailable`].
    #[must_use]
    pub fn meter_source(self) -> MeterSource {
        match self {
            LeaseState::IdleMeter => MeterSource::Sidecar,
            LeaseState::Active => MeterSource::StreamingLeg,
            _ => MeterSource::Unavailable,
        }
    }
}

/// An event fed into the [`AudioLeaseMachine`]. **Reply** events carry a
/// `generation` and are generation-fenced (a non-current generation is a stale
/// echo of an abandoned attempt and is dropped); **control** events carry none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseInput {
    StreamStartRequested,
    StreamStopRequested,
    Cancel,
    Timeout,
    RecoveryTrigger,
    DeviceRemoved,
    DeviceReturned,
    SidecarReleaseAck { generation: u64 },
    StreamingStarted { generation: u64 },
    StreamingStartFailed { generation: u64 },
    StreamingReleaseAck { generation: u64 },
    SidecarOwnershipConfirmed { generation: u64 },
    SidecarReopenFailed { generation: u64 },
}

impl LeaseInput {
    /// The generation of a reply event, or `None` for a control event.
    #[must_use]
    fn reply_generation(&self) -> Option<u64> {
        match self {
            LeaseInput::SidecarReleaseAck { generation }
            | LeaseInput::StreamingStarted { generation }
            | LeaseInput::StreamingStartFailed { generation }
            | LeaseInput::StreamingReleaseAck { generation }
            | LeaseInput::SidecarOwnershipConfirmed { generation }
            | LeaseInput::SidecarReopenFailed { generation } => Some(*generation),
            _ => None,
        }
    }

    /// A stable label for error/trace messages.
    #[must_use]
    fn label(&self) -> &'static str {
        match self {
            LeaseInput::StreamStartRequested => "stream-start-requested",
            LeaseInput::StreamStopRequested => "stream-stop-requested",
            LeaseInput::Cancel => "cancel",
            LeaseInput::Timeout => "timeout",
            LeaseInput::RecoveryTrigger => "recovery-trigger",
            LeaseInput::DeviceRemoved => "device-removed",
            LeaseInput::DeviceReturned => "device-returned",
            LeaseInput::SidecarReleaseAck { .. } => "sidecar-release-ack",
            LeaseInput::StreamingStarted { .. } => "streaming-started",
            LeaseInput::StreamingStartFailed { .. } => "streaming-start-failed",
            LeaseInput::StreamingReleaseAck { .. } => "streaming-release-ack",
            LeaseInput::SidecarOwnershipConfirmed { .. } => "sidecar-ownership-confirmed",
            LeaseInput::SidecarReopenFailed { .. } => "sidecar-reopen-failed",
        }
    }
}

/// A side effect the machine asks its host to perform. The `generation` on a
/// device command is the value the host MUST echo on the resulting reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAction {
    ReleaseSidecar { generation: u64 },
    StartStreaming { generation: u64 },
    ReopenSidecar { generation: u64 },
    Meter(MeterSource),
    FailStart(StartFailure),
    ParkUnavailable,
}

/// A protocol-ordering violation — a control event in a state that rejects it.
/// (Stale replies are silently fenced, not errored.)
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseError {
    #[error("lease input {input} invalid in state {state:?}")]
    InvalidTransition {
        state: LeaseState,
        input: &'static str,
    },
}

/// The pure ALSA meter-lease FSM for one selected audio device. Generation-fenced:
/// every accepted transition increments the generation, so each armed command's
/// reply carries a unique generation and any late/duplicate reply is dropped.
#[derive(Debug, Clone)]
pub struct AudioLeaseMachine {
    state: LeaseState,
    generation: u64,
}

impl AudioLeaseMachine {
    /// Start in [`LeaseState::IdleMeter`] — the sidecar already owns the device.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: LeaseState::IdleMeter,
            generation: 0,
        }
    }

    /// Start parked [`LeaseState::Unavailable`] — no idle sidecar (embedded-HDMI
    /// while idle, or `audio.mode = none/silence`).
    #[must_use]
    pub fn parked() -> Self {
        Self {
            state: LeaseState::Unavailable,
            generation: 0,
        }
    }

    /// The current lease state.
    #[must_use]
    pub fn state(&self) -> LeaseState {
        self.state
    }

    /// The current generation (the value host device-command replies echo).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The bounded timer to arm for the current state, or `None` for a stable one.
    #[must_use]
    pub fn timeout(&self) -> Option<Duration> {
        match self.state {
            LeaseState::Releasing => Some(RELEASE_TIMEOUT),
            LeaseState::Acquiring => Some(ACQUIRE_TIMEOUT),
            LeaseState::Restoring => Some(RESTORE_TIMEOUT),
            LeaseState::Reacquiring => Some(REACQUIRE_TIMEOUT),
            LeaseState::IdleMeter | LeaseState::Active | LeaseState::Unavailable => None,
        }
    }

    /// Advance by one input: host actions for an accepted transition, an empty vec
    /// for a silently-fenced stale reply, or a typed error for an out-of-order
    /// control event. Per-transition rationale is tabulated in ADR-0007.
    ///
    /// # Errors
    /// [`LeaseError::InvalidTransition`] when a control event is invalid here.
    #[allow(clippy::needless_pass_by_value)]
    pub fn step(&mut self, input: LeaseInput) -> Result<Vec<LeaseAction>, LeaseError> {
        use LeaseInput as In;
        use LeaseState as S;

        // Generation fence: a reply carrying a superseded generation is a stale
        // echo of an already-abandoned attempt — drop it silently from ANY state.
        if let Some(g) = input.reply_generation() {
            if g != self.generation {
                return Ok(Vec::new());
            }
        }

        match (self.state, &input) {
            (S::IdleMeter, In::StreamStartRequested) => {
                let g = self.advance(S::Releasing);
                Ok(vec![
                    LeaseAction::ReleaseSidecar { generation: g },
                    LeaseAction::Meter(MeterSource::Unavailable),
                ])
            }
            (S::IdleMeter, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![
                    LeaseAction::Meter(MeterSource::Unavailable),
                    LeaseAction::ParkUnavailable,
                ])
            }

            (S::Releasing, In::SidecarReleaseAck { .. }) => {
                let g = self.advance(S::Acquiring);
                Ok(vec![LeaseAction::StartStreaming { generation: g }])
            }
            (S::Releasing, In::Timeout) => {
                // No release ack ⇒ the release is *unknown*, never inferred as done:
                // fail the start typed device_busy, then RE-CONFIRM ownership.
                let g = self.advance(S::Reacquiring);
                Ok(vec![
                    LeaseAction::FailStart(StartFailure::DeviceBusy),
                    LeaseAction::ReopenSidecar { generation: g },
                    LeaseAction::Meter(MeterSource::Unavailable),
                ])
            }
            (S::Releasing, In::Cancel) => {
                let g = self.advance(S::Reacquiring);
                Ok(vec![
                    LeaseAction::ReopenSidecar { generation: g },
                    LeaseAction::Meter(MeterSource::Unavailable),
                ])
            }
            (S::Releasing, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![
                    LeaseAction::FailStart(StartFailure::DeviceBusy),
                    LeaseAction::Meter(MeterSource::Unavailable),
                    LeaseAction::ParkUnavailable,
                ])
            }

            (S::Acquiring, In::StreamingStarted { .. }) => {
                self.advance(S::Active);
                Ok(vec![LeaseAction::Meter(MeterSource::StreamingLeg)])
            }
            (S::Acquiring, In::StreamingStartFailed { .. } | In::Timeout) => {
                let g = self.advance(S::Reacquiring);
                Ok(vec![
                    LeaseAction::FailStart(StartFailure::StartFailed),
                    LeaseAction::ReopenSidecar { generation: g },
                    LeaseAction::Meter(MeterSource::Unavailable),
                ])
            }
            (S::Acquiring, In::Cancel) => {
                let g = self.advance(S::Reacquiring);
                Ok(vec![
                    LeaseAction::ReopenSidecar { generation: g },
                    LeaseAction::Meter(MeterSource::Unavailable),
                ])
            }
            (S::Acquiring, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![
                    LeaseAction::FailStart(StartFailure::StartFailed),
                    LeaseAction::Meter(MeterSource::Unavailable),
                    LeaseAction::ParkUnavailable,
                ])
            }

            (S::Active, In::StreamStopRequested) => {
                self.advance(S::Restoring);
                Ok(vec![LeaseAction::Meter(MeterSource::Unavailable)])
            }
            (S::Active, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![
                    LeaseAction::Meter(MeterSource::Unavailable),
                    LeaseAction::ParkUnavailable,
                ])
            }

            (S::Restoring, In::StreamingReleaseAck { .. }) => {
                let g = self.advance(S::Reacquiring);
                Ok(vec![LeaseAction::ReopenSidecar { generation: g }])
            }
            (S::Restoring, In::Timeout) => {
                // Streaming-side release un-acked ⇒ ownership UNDEFINED; reopening
                // could double-open, so parking is the only safe terminal.
                self.advance(S::Unavailable);
                Ok(vec![LeaseAction::ParkUnavailable])
            }
            (S::Restoring, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![LeaseAction::ParkUnavailable])
            }

            (S::Reacquiring, In::SidecarOwnershipConfirmed { .. }) => {
                self.advance(S::IdleMeter);
                Ok(vec![LeaseAction::Meter(MeterSource::Sidecar)])
            }
            (S::Reacquiring, In::SidecarReopenFailed { .. } | In::Timeout) => {
                // Ownership unconfirmed ⇒ NEVER a bare revert to IdleMeter.
                self.advance(S::Unavailable);
                Ok(vec![LeaseAction::ParkUnavailable])
            }
            (S::Reacquiring, In::DeviceRemoved) => {
                self.advance(S::Unavailable);
                Ok(vec![LeaseAction::ParkUnavailable])
            }

            (S::Unavailable, In::RecoveryTrigger | In::DeviceReturned) => {
                let g = self.advance(S::Reacquiring);
                Ok(vec![LeaseAction::ReopenSidecar { generation: g }])
            }
            (S::Unavailable, In::StreamStartRequested) => {
                let g = self.advance(S::Acquiring);
                Ok(vec![LeaseAction::StartStreaming { generation: g }])
            }

            (state, _) => Err(LeaseError::InvalidTransition {
                state,
                input: input.label(),
            }),
        }
    }

    /// Increment the generation and move to `next`; the returned generation is the
    /// value armed commands carry and their replies must echo.
    fn advance(&mut self, next: LeaseState) -> u64 {
        self.generation += 1;
        self.state = next;
        self.generation
    }
}

impl Default for AudioLeaseMachine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(m: &mut AudioLeaseMachine, input: LeaseInput) -> Vec<LeaseAction> {
        m.step(input).expect("accepted")
    }

    #[test]
    fn new_starts_idle_and_default_matches() {
        let m = AudioLeaseMachine::new();
        assert_eq!(m.state(), LeaseState::IdleMeter);
        assert_eq!(m.generation(), 0);
        assert_eq!(AudioLeaseMachine::default().state(), LeaseState::IdleMeter);
    }

    #[test]
    fn parked_starts_unavailable_and_streams_without_a_sidecar() {
        let mut m = AudioLeaseMachine::parked();
        assert_eq!(m.state(), LeaseState::Unavailable);
        let g = m.generation();
        let acts = ok(&mut m, LeaseInput::StreamStartRequested);
        assert_eq!(
            acts,
            vec![LeaseAction::StartStreaming { generation: g + 1 }]
        );
        assert_eq!(m.state(), LeaseState::Acquiring);
    }

    #[test]
    fn recovery_and_hotplug_return_both_reopen_from_parked() {
        for trigger in [LeaseInput::RecoveryTrigger, LeaseInput::DeviceReturned] {
            let mut m = AudioLeaseMachine::parked();
            let acts = ok(&mut m, trigger);
            assert_eq!(acts, vec![LeaseAction::ReopenSidecar { generation: 1 }]);
            assert_eq!(m.state(), LeaseState::Reacquiring);
        }
    }

    #[test]
    fn only_transient_states_arm_a_timer() {
        assert_eq!(AudioLeaseMachine::new().timeout(), None);
        assert_eq!(AudioLeaseMachine::parked().timeout(), None);
        let mut m = AudioLeaseMachine::new();
        ok(&mut m, LeaseInput::StreamStartRequested);
        assert_eq!(m.timeout(), Some(RELEASE_TIMEOUT));
        let g = m.generation();
        ok(&mut m, LeaseInput::SidecarReleaseAck { generation: g });
        assert_eq!(m.timeout(), Some(ACQUIRE_TIMEOUT));
    }

    #[test]
    fn meter_source_maps_the_stable_owner() {
        assert_eq!(LeaseState::IdleMeter.meter_source(), MeterSource::Sidecar);
        assert_eq!(LeaseState::Active.meter_source(), MeterSource::StreamingLeg);
        for s in [
            LeaseState::Releasing,
            LeaseState::Acquiring,
            LeaseState::Restoring,
            LeaseState::Reacquiring,
            LeaseState::Unavailable,
        ] {
            assert_eq!(s.meter_source(), MeterSource::Unavailable);
        }
    }

    #[test]
    fn start_failure_wire_codes_are_stable() {
        assert_eq!(StartFailure::DeviceBusy.as_str(), "audio.device_busy");
        assert_eq!(StartFailure::StartFailed.as_str(), "audio.start_failed");
    }

    #[test]
    fn device_removed_parks_from_every_owning_state() {
        let mut idle = AudioLeaseMachine::new();
        assert_eq!(
            idle.step(LeaseInput::DeviceRemoved).unwrap().last(),
            Some(&LeaseAction::ParkUnavailable)
        );
        assert_eq!(idle.state(), LeaseState::Unavailable);

        let mut active = AudioLeaseMachine::new();
        ok(&mut active, LeaseInput::StreamStartRequested);
        let g = active.generation();
        ok(&mut active, LeaseInput::SidecarReleaseAck { generation: g });
        let g = active.generation();
        ok(&mut active, LeaseInput::StreamingStarted { generation: g });
        assert_eq!(active.state(), LeaseState::Active);
        ok(&mut active, LeaseInput::DeviceRemoved);
        assert_eq!(active.state(), LeaseState::Unavailable);
    }

    #[test]
    fn cancel_before_ack_reacquires_without_a_start_failure() {
        let mut m = AudioLeaseMachine::new();
        ok(&mut m, LeaseInput::StreamStartRequested);
        let acts = ok(&mut m, LeaseInput::Cancel);
        assert!(!acts.iter().any(|a| matches!(a, LeaseAction::FailStart(_))));
        assert_eq!(m.state(), LeaseState::Reacquiring);
    }

    #[test]
    fn post_ack_acquisition_failure_returns_ownership_to_the_sidecar() {
        let mut m = AudioLeaseMachine::new();
        ok(&mut m, LeaseInput::StreamStartRequested);
        let g = m.generation();
        ok(&mut m, LeaseInput::SidecarReleaseAck { generation: g });
        let g = m.generation();
        let acts = ok(&mut m, LeaseInput::StreamingStartFailed { generation: g });
        assert!(acts.contains(&LeaseAction::FailStart(StartFailure::StartFailed)));
        assert_eq!(m.state(), LeaseState::Reacquiring);
    }

    #[test]
    fn restoring_release_timeout_parks_never_reopens() {
        let mut m = AudioLeaseMachine::new();
        ok(&mut m, LeaseInput::StreamStartRequested);
        let g = m.generation();
        ok(&mut m, LeaseInput::SidecarReleaseAck { generation: g });
        let g = m.generation();
        ok(&mut m, LeaseInput::StreamingStarted { generation: g });
        ok(&mut m, LeaseInput::StreamStopRequested);
        let acts = ok(&mut m, LeaseInput::Timeout);
        assert_eq!(acts, vec![LeaseAction::ParkUnavailable]);
        assert_eq!(m.state(), LeaseState::Unavailable);
    }

    #[test]
    fn out_of_order_control_event_is_a_typed_error() {
        let mut m = AudioLeaseMachine::new();
        let err = m.step(LeaseInput::StreamStopRequested).unwrap_err();
        assert_eq!(
            err,
            LeaseError::InvalidTransition {
                state: LeaseState::IdleMeter,
                input: "stream-stop-requested",
            }
        );
    }
}
