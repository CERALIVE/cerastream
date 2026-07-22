//! The host that wires the pure [`AudioLeaseMachine`] (ADR-0007) to a real ALSA
//! device effect — turning the FSM's [`LeaseAction`]s into device open/close calls
//! and per-owner level observations, throttled to ≤10 Hz.
//!
//! The device effect is abstracted behind [`MeterSidecar`] so the wiring is
//! exercised end-to-end with a fake (counting opens, asserting single-open) and
//! production drives an `alsasrc → level → fakesink` sidecar ([`super::meter_sidecar`]).
//! The FSM decides *when* ownership moves; this host performs the moves and never
//! infers a release from a timer — a `ReleaseSidecar`/`ReopenSidecar` action runs
//! the bounded device call and feeds the *positive* ack (or the failure) back into
//! the machine under the same generation the action carried.

use std::time::Instant;

use super::audio_lease::{
    AudioLeaseMachine, LeaseAction, LeaseInput, LeaseState, MeterSource, StartFailure,
};
use super::levels::{AudioLevel, LevelThrottle};

/// The single ALSA capture handle the meter arbitrates — opened by exactly one
/// party at a time (ADR-0007 §5, no-double-open). Production is the gst sidecar;
/// tests inject a fake that counts opens and rejects a double-open.
pub trait MeterSidecar {
    /// Open the device and start sampling. `true` iff the handle is now held.
    fn open(&mut self) -> bool;
    /// Stop sampling and close the handle within the bound. `true` iff it reached
    /// a closed state (device released); `false` means the release is unknown.
    fn close(&mut self) -> bool;
    /// The latest level sample since the last poll, if any (meaningful only open).
    fn poll_level(&mut self) -> Option<AudioLevel>;
    /// Whether this sidecar currently holds the handle.
    fn is_open(&self) -> bool;
}

/// Which confirmed owner produced a level (mirrors the wire `MeterOwner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeterOwner {
    Sidecar,
    Streaming,
}

/// Why the meter reports no real level (mirrors the wire `MeterUnavailableReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    DeviceBusy,
    NoDevice,
    ModeNone,
    Handoff,
}

/// One meter output the host hands to the IPC layer — a real level from the current
/// owner, or an `unavailable` marker. Never a fabricated silence level.
#[derive(Debug, Clone, PartialEq)]
pub enum MeterObservation {
    Level {
        owner: MeterOwner,
        rms_db: Vec<f64>,
        peak_db: Vec<f64>,
    },
    Unavailable {
        reason: UnavailableReason,
    },
}

/// The result of asking the host to begin a stream-start handoff: the sidecar has
/// positively released the device (`Ok`, the caller may open the program graph) or
/// it could not, typed [`StartFailure`] (`Err`, the caller fails the start).
pub type HandoffResult = Result<(), StartFailure>;

fn owner_of(source: MeterSource) -> Option<MeterOwner> {
    match source {
        MeterSource::Sidecar => Some(MeterOwner::Sidecar),
        MeterSource::StreamingLeg => Some(MeterOwner::Streaming),
        MeterSource::Unavailable => None,
    }
}

fn reason_of(failure: StartFailure) -> UnavailableReason {
    match failure {
        StartFailure::DeviceBusy => UnavailableReason::DeviceBusy,
        StartFailure::StartFailed => UnavailableReason::Handoff,
    }
}

/// Binds one [`AudioLeaseMachine`] to a [`MeterSidecar`]. Drives the FSM's actions
/// into device calls, tracks the current owner + a ≤10 Hz throttle, and buffers the
/// [`MeterObservation`]s the caller drains and publishes. `parked` mode
/// (`audio.mode = none/silence`, or embedded-HDMI while idle) starts `Unavailable`.
pub struct AudioMeterHost<S: MeterSidecar> {
    machine: AudioLeaseMachine,
    sidecar: S,
    throttle: LevelThrottle,
    origin: Instant,
    identity: Option<String>,
    owner: Option<MeterOwner>,
    last: Option<MeterObservation>,
    /// The deadline armed for the current transient state, feeding `Timeout` when
    /// elapsed. `None` in a stable/parked state.
    deadline: Option<Instant>,
    pending: Vec<MeterObservation>,
    /// `true` for a permanently-parked `audio.mode = none/silence` host — its
    /// `unavailable` reason is always `ModeNone`, never a synthesized level.
    mode_none: bool,
    /// The `unavailable` reason an in-flight `FailStart` dictates for the next
    /// emit within the same drive (e.g. a `device_busy` release timeout), cleared
    /// after it is consumed.
    fail_reason: Option<UnavailableReason>,
}

impl<S: MeterSidecar> AudioMeterHost<S> {
    /// A host owning a live sidecar (`audio.mode = alsa-device`): the sidecar has
    /// already opened the device, so the machine starts in `IdleMeter`.
    #[must_use]
    pub fn new(sidecar: S, identity: Option<String>) -> Self {
        Self {
            machine: AudioLeaseMachine::new(),
            sidecar,
            throttle: LevelThrottle::default(),
            origin: Instant::now(),
            identity,
            owner: Some(MeterOwner::Sidecar),
            last: None,
            deadline: None,
            pending: Vec::new(),
            mode_none: false,
            fail_reason: None,
        }
    }

    /// A parked host with no idle sidecar. `mode_none` (`audio.mode = none/silence`)
    /// stays `Unavailable` forever emitting `ModeNone`; otherwise (embedded-HDMI
    /// while idle) it parks emitting `NoDevice` and can later reopen on hotplug.
    #[must_use]
    pub fn parked(sidecar: S, identity: Option<String>, mode_none: bool) -> Self {
        let reason = if mode_none {
            UnavailableReason::ModeNone
        } else {
            UnavailableReason::NoDevice
        };
        Self {
            machine: AudioLeaseMachine::parked(),
            sidecar,
            throttle: LevelThrottle::default(),
            origin: Instant::now(),
            identity,
            owner: None,
            last: Some(MeterObservation::Unavailable { reason }),
            deadline: None,
            pending: vec![MeterObservation::Unavailable { reason }],
            mode_none,
            fail_reason: None,
        }
    }

    /// The current lease state (for tests / diagnostics).
    #[must_use]
    pub fn state(&self) -> LeaseState {
        self.machine.state()
    }

    /// True in a stable idle state (`IdleMeter` or parked `Unavailable`) where the
    /// host may safely be rebuilt for a different device — never mid-handoff or
    /// during a live stream, where a rebuild would corrupt the in-flight lease.
    #[must_use]
    pub fn is_idle_stable(&self) -> bool {
        matches!(
            self.machine.state(),
            LeaseState::IdleMeter | LeaseState::Unavailable
        )
    }

    /// The stable device identity (`stable_id`) the meter reports as its source.
    #[must_use]
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// The hydration snapshot for a late subscriber: the last known level, or an
    /// `unavailable` marker when no owner is live (ADR-0007 §8).
    #[must_use]
    pub fn snapshot(&self) -> MeterObservation {
        self.last.clone().unwrap_or(MeterObservation::Unavailable {
            reason: self.unavailable_reason(),
        })
    }

    /// Drain the observations buffered since the last call (the caller publishes
    /// each on the `audio-level` topic).
    pub fn drain(&mut self) -> Vec<MeterObservation> {
        std::mem::take(&mut self.pending)
    }

    /// Begin a stream-start device handoff and drive it to the release ack in one
    /// call (the engine's linear start path): release the sidecar so the program
    /// graph can open the device. Returns `Ok` once the release is positively acked
    /// (state `Acquiring`, the program may now start), or `Err` typed
    /// [`StartFailure::DeviceBusy`] when the release could not be confirmed.
    pub fn begin_stream_handoff(&mut self, now: Instant) -> HandoffResult {
        self.on_stream_starting(now);
        self.complete_stream_handoff(now)
    }

    /// Request the start handoff without yet acking the release: enter `Releasing`
    /// and arm the release timeout. Pair with [`Self::complete_stream_handoff`], or
    /// abort with [`Self::cancel_stream_handoff`] before the ack.
    pub fn on_stream_starting(&mut self, now: Instant) {
        let _ = self.drive(LeaseInput::StreamStartRequested, now);
    }

    /// Run the sidecar release and feed its ack: `Ok` (release confirmed ⇒
    /// `Acquiring`) or `Err` typed `device_busy` (release unknown). A no-op unless
    /// a start is in flight (`Releasing`).
    pub fn complete_stream_handoff(&mut self, now: Instant) -> HandoffResult {
        if self.machine.state() != LeaseState::Releasing {
            return Ok(());
        }
        match self.close_and_ack(now) {
            Some(f) => Err(f),
            None => Ok(()),
        }
    }

    /// Abort an in-flight start handoff (before OR after the release ack): the
    /// sidecar reacquires the device via `Reacquiring` with NO typed start failure.
    /// A confirmation-gated reopen — a still-held device parks `Unavailable` rather
    /// than double-opening.
    pub fn cancel_stream_handoff(&mut self, now: Instant) {
        let _ = self.drive(LeaseInput::Cancel, now);
    }

    /// Confirm the program graph reached PLAYING (`Active`) or failed to start
    /// (reacquire the sidecar). Called after the caller acts on a successful
    /// [`Self::begin_stream_handoff`].
    pub fn confirm_stream_started(&mut self, started: bool, now: Instant) {
        let g = self.machine.generation();
        let input = if started {
            LeaseInput::StreamingStarted { generation: g }
        } else {
            LeaseInput::StreamingStartFailed { generation: g }
        };
        let _ = self.drive(input, now);
    }

    /// A stream stop has begun: the program pipeline is tearing down (`Active →
    /// Restoring`), arming the release timeout. Pair with [`Self::on_stream_released`]
    /// once teardown confirms the device is closed; if that confirmation never
    /// arrives, the tick timeout parks `Unavailable` (reopening could double-open).
    pub fn on_stream_stopping(&mut self, now: Instant) {
        let _ = self.drive(LeaseInput::StreamStopRequested, now);
    }

    /// The program pipeline reached NULL and released the device: reopen the idle
    /// sidecar (`Restoring → Reacquiring → IdleMeter`). A no-op unless a stop is
    /// in flight (`Restoring`).
    pub fn on_stream_released(&mut self, now: Instant) {
        if self.machine.state() == LeaseState::Restoring {
            let g = self.machine.generation();
            let _ = self.drive(LeaseInput::StreamingReleaseAck { generation: g }, now);
        }
    }

    /// The selected device was hot-unplugged: park `Unavailable` from any state.
    pub fn on_device_removed(&mut self, now: Instant) {
        let _ = self.drive(LeaseInput::DeviceRemoved, now);
    }

    /// The device returned (hotplug) or an operator recovery fired: attempt to
    /// reopen the idle sidecar via `Reacquiring`.
    pub fn on_device_returned(&mut self, now: Instant) {
        let _ = self.drive(LeaseInput::DeviceReturned, now);
    }

    /// Poll the current owner for a fresh level and fire the bounded timeout when
    /// elapsed. Called on the engine tick; publishes at most one throttled level.
    pub fn tick(&mut self, now: Instant) {
        if let Some(deadline) = self.deadline {
            if now >= deadline {
                let _ = self.drive(LeaseInput::Timeout, now);
            }
        }
        if self.machine.state() == LeaseState::IdleMeter {
            if let Some(level) = self.sidecar.poll_level() {
                self.emit_level(MeterOwner::Sidecar, level, now);
            }
        }
    }

    /// Feed a streaming-leg level (the program audio `level` tap) during `Active`.
    /// Ignored when the streaming leg is not the confirmed owner.
    pub fn note_streaming_level(&mut self, level: AudioLevel, now: Instant) {
        if self.owner == Some(MeterOwner::Streaming) {
            self.emit_level(MeterOwner::Streaming, level, now);
        }
    }

    /// Step the machine and execute the resulting actions, looping over the
    /// auto-follow-up ack a device call produces. Returns a [`StartFailure`] if a
    /// `FailStart` action fired. `now` seeds the transient-state deadline.
    fn drive(&mut self, input: LeaseInput, now: Instant) -> Option<StartFailure> {
        let mut failure = None;
        let mut next = Some(input);
        while let Some(input) = next.take() {
            let Ok(actions) = self.machine.step(input) else {
                break;
            };
            self.arm_deadline(now);
            for action in actions {
                match action {
                    LeaseAction::ReopenSidecar { generation } => {
                        next = Some(if self.sidecar.open() {
                            LeaseInput::SidecarOwnershipConfirmed { generation }
                        } else {
                            LeaseInput::SidecarReopenFailed { generation }
                        });
                    }
                    LeaseAction::Meter(source) => self.set_owner(source),
                    LeaseAction::FailStart(f) => {
                        failure = Some(f);
                        self.fail_reason = Some(reason_of(f));
                    }
                    LeaseAction::ParkUnavailable => self.emit_unavailable(),
                    LeaseAction::ReleaseSidecar { .. } | LeaseAction::StartStreaming { .. } => {}
                }
            }
        }
        self.fail_reason = None;
        failure
    }

    /// Perform the `Releasing`-state sidecar close and feed the positive ack
    /// (release confirmed ⇒ `SidecarReleaseAck`) or the `Timeout` (release
    /// unknown ⇒ typed `device_busy`) back into the machine under the current
    /// generation.
    fn close_and_ack(&mut self, now: Instant) -> Option<StartFailure> {
        let g = self.machine.generation();
        let input = if self.sidecar.close() {
            LeaseInput::SidecarReleaseAck { generation: g }
        } else {
            LeaseInput::Timeout
        };
        self.drive(input, now)
    }

    fn set_owner(&mut self, source: MeterSource) {
        self.owner = owner_of(source);
        if self.owner.is_none() {
            self.emit_unavailable();
        }
    }

    fn emit_unavailable(&mut self) {
        let reason = self
            .fail_reason
            .unwrap_or_else(|| self.unavailable_reason());
        let obs = MeterObservation::Unavailable { reason };
        // Coalesce a run of identical `unavailable` markers (e.g. Meter(Unavailable)
        // immediately followed by ParkUnavailable) into a single event.
        if self.last.as_ref() == Some(&obs) {
            return;
        }
        self.last = Some(obs.clone());
        self.pending.push(obs);
    }

    fn emit_level(&mut self, owner: MeterOwner, level: AudioLevel, now: Instant) {
        if !self.throttle.should_emit(self.now_us(now)) {
            return;
        }
        let obs = MeterObservation::Level {
            owner,
            rms_db: level.rms_db,
            peak_db: level.peak_db,
        };
        self.last = Some(obs.clone());
        self.pending.push(obs);
    }

    /// The reason an `unavailable` carries when no `FailStart` dictates one: a
    /// none/silence host is always `ModeNone`; a parked machine (device gone or
    /// unconfirmed) is `NoDevice`; a transient handoff gap is `Handoff`.
    fn unavailable_reason(&self) -> UnavailableReason {
        if self.mode_none {
            return UnavailableReason::ModeNone;
        }
        match self.machine.state() {
            LeaseState::Unavailable => UnavailableReason::NoDevice,
            _ => UnavailableReason::Handoff,
        }
    }

    fn arm_deadline(&mut self, now: Instant) {
        self.deadline = self.machine.timeout().map(|d| now + d);
    }

    fn now_us(&self, now: Instant) -> i64 {
        i64::try_from(now.saturating_duration_since(self.origin).as_micros()).unwrap_or(i64::MAX)
    }
}
