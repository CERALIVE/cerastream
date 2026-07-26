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

use std::time::{Duration, Instant};

use super::audio_lease::{
    AudioLeaseMachine, LeaseAction, LeaseInput, LeaseState, MeterSource, StartFailure,
};
use super::levels::{AudioLevel, LevelThrottle};
use super::meter_types::{owner_of, reason_of};

pub use super::meter_types::{
    HandoffResult, MeterObservation, MeterOwner, MeterSidecar, UnavailableReason,
};

/// How long the streaming leg may own the meter without delivering a sample before
/// the meter reports `unavailable`.
///
/// The streaming half of §10's delivery confirmation: owning the meter is a claim,
/// delivering a sample is the proof. A program graph carrying no `level` tap at all
/// (audio disabled, or embedded in a network ingest leg) would otherwise leave the
/// meter emitting NOTHING for the whole session — the operator sees a meter stuck
/// `pending` and cannot tell it apart from a hung UI. Generous next to the tap's
/// 10 Hz post interval, so only a real stall trips it.
const STREAMING_LEVEL_TIMEOUT: Duration = Duration::from_secs(2);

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
    /// Whether this device has ever delivered a real (≥1 channel) sample. Keys on
    /// sample DELIVERY, not on loudness: a working card in a silent room still
    /// posts levels (at the `-inf` floor), whereas a card that opens but is never
    /// triggered posts nothing at all. The engine's device selection uses this to
    /// tell "this device is quiet" apart from "this device is not running".
    produced_level: bool,
    /// The `unavailable` reason an in-flight `FailStart` dictates for the next
    /// emit within the same drive (e.g. a `device_busy` release timeout), cleared
    /// after it is consumed.
    fail_reason: Option<UnavailableReason>,
    /// When the streaming leg's [`STREAMING_LEVEL_TIMEOUT`] expires. Armed while the
    /// streaming leg owns the meter, re-armed by every delivered sample.
    streaming_deadline: Option<Instant>,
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
            produced_level: false,
            fail_reason: None,
            streaming_deadline: None,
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
            produced_level: false,
            fail_reason: None,
            streaming_deadline: None,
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

    /// True while the idle sidecar is the confirmed owner (`IdleMeter`) — the only
    /// state in which this device is expected to be delivering samples.
    #[must_use]
    pub fn is_metering(&self) -> bool {
        self.machine.state() == LeaseState::IdleMeter
    }

    /// True while parked with no confirmed owner (`Unavailable`). Recoverable via
    /// [`Self::on_device_returned`] — the ADR's confirmation-gated re-entry.
    #[must_use]
    pub fn is_parked(&self) -> bool {
        self.machine.state() == LeaseState::Unavailable
    }

    /// Whether this device has ever delivered a real (≥1 channel) sample. Keys on
    /// sample delivery, not on loudness — a working card in a silent room still
    /// posts levels at the floor, an untriggered card posts nothing — so a caller
    /// can tell "quiet device" from "device that never started". Sticky: a device
    /// that has proven it produces audio is never re-judged as untriggered.
    #[must_use]
    pub fn has_produced_level(&self) -> bool {
        self.produced_level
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
        self.check_streaming_delivery(now);
    }

    /// Feed a streaming-leg level (the program audio `level` tap) during `Active`.
    /// Ignored when the streaming leg is not the confirmed owner.
    pub fn note_streaming_level(&mut self, level: AudioLevel, now: Instant) {
        if self.owner != Some(MeterOwner::Streaming) {
            return;
        }
        // Delivery, not emission: a sample the ≤10 Hz throttle drops still proves the
        // program leg is clocking audio, so it must clear the stall deadline too.
        self.arm_streaming_deadline(now);
        self.emit_level(MeterOwner::Streaming, level, now);
    }

    /// The streaming leg has owned the meter for a whole [`STREAMING_LEVEL_TIMEOUT`]
    /// without delivering a sample: report the gap rather than going silently dark.
    fn check_streaming_delivery(&mut self, now: Instant) {
        if self.owner != Some(MeterOwner::Streaming) {
            self.streaming_deadline = None;
            return;
        }
        if self.streaming_deadline.is_some_and(|at| now >= at) {
            self.arm_streaming_deadline(now);
            self.emit_unavailable_reason(UnavailableReason::NoDevice);
        }
    }

    fn arm_streaming_deadline(&mut self, now: Instant) {
        self.streaming_deadline = Some(now + STREAMING_LEVEL_TIMEOUT);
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
                    LeaseAction::Meter(source) => self.set_owner(source, now),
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

    fn set_owner(&mut self, source: MeterSource, now: Instant) {
        self.owner = owner_of(source);
        match self.owner {
            None => self.emit_unavailable(),
            // The streaming leg is on the clock from the moment it takes the meter.
            Some(MeterOwner::Streaming) => self.arm_streaming_deadline(now),
            Some(MeterOwner::Sidecar) => self.streaming_deadline = None,
        }
    }

    fn emit_unavailable(&mut self) {
        let reason = self
            .fail_reason
            .unwrap_or_else(|| self.unavailable_reason());
        self.emit_unavailable_reason(reason);
    }

    fn emit_unavailable_reason(&mut self, reason: UnavailableReason) {
        let reason = if self.mode_none {
            UnavailableReason::ModeNone
        } else {
            reason
        };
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
        // A level with no channels carries no reading. Publishing it would claim a
        // live meter for a device that has produced nothing — the same "never a
        // fabricated level" rule ADR-0007 §8 states for silence. Dropped before the
        // throttle so it cannot consume a real sample's emit slot either.
        if level.rms_db.is_empty() && level.peak_db.is_empty() {
            return;
        }
        // Delivery is what the flag records, so it is set before the rate limiter:
        // a sample dropped by the throttle still proves the device is running.
        // Sidecar-only: §10's demotion judges whether THIS host's own device can be
        // opened and clocked, and the program leg may well be on a different card.
        self.produced_level |= owner == MeterOwner::Sidecar;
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
