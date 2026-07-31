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
    pub(super) machine: AudioLeaseMachine,
    pub(super) sidecar: S,
    pub(super) throttle: LevelThrottle,
    pub(super) origin: Instant,
    pub(super) identity: Option<String>,
    pub(super) owner: Option<MeterOwner>,
    pub(super) last: Option<MeterObservation>,
    /// The deadline armed for the current transient state, feeding `Timeout` when
    /// elapsed. `None` in a stable/parked state.
    pub(super) deadline: Option<Instant>,
    pub(super) pending: Vec<MeterObservation>,
    /// `true` for a permanently-parked `audio.mode = none/silence` host — its
    /// `unavailable` reason is always `ModeNone`, never a synthesized level.
    pub(super) mode_none: bool,
    /// Whether this device has ever delivered a real (≥1 channel) sample. Keys on
    /// sample DELIVERY, not on loudness: a working card in a silent room still
    /// posts levels (at the `-inf` floor), whereas a card that opens but is never
    /// triggered posts nothing at all. The engine's device selection uses this to
    /// tell "this device is quiet" apart from "this device is not running".
    pub(super) produced_level: bool,
    /// The `unavailable` reason an in-flight `FailStart` dictates for the next
    /// emit within the same drive (e.g. a `device_busy` release timeout), cleared
    /// after it is consumed.
    pub(super) fail_reason: Option<UnavailableReason>,
    /// When the streaming leg's [`STREAMING_LEVEL_TIMEOUT`] expires. Armed while the
    /// streaming leg owns the meter, re-armed by every delivered sample.
    pub(super) streaming_deadline: Option<Instant>,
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

    /// True while the sidecar has released and the program pipeline is opening the
    /// device — the window whose bounded timer reopens the sidecar, which a caller
    /// that can positively resolve the handoff itself must be able to suppress.
    #[must_use]
    pub fn is_acquiring(&self) -> bool {
        self.machine.state() == LeaseState::Acquiring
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

    /// Whether the sidecar still holds its ALSA handle. The lease state says what
    /// the protocol BELIEVES; this says what the device layer actually reports, and
    /// a caller handing the device to a stream needs the second one — a release the
    /// sidecar acked but did not perform would hand out a device we still hold.
    #[must_use]
    pub fn holds_device(&self) -> bool {
        self.sidecar.is_open()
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
            // The sidecar's own bus error is the in-band "device is gone" signal, and
            // it lands before the 1 s `/proc/asound` presence poll withdraws the card.
            // Treating it as a removal is what releases the handle promptly instead of
            // leaving `alsasrc` retrying reads against a deleted node.
            if self.sidecar.take_device_error() {
                self.on_device_removed(now);
            } else if let Some(level) = self.sidecar.poll_level() {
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
                    LeaseAction::ParkUnavailable => {
                        self.release_parked_handle();
                        self.emit_unavailable();
                    }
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

    /// Parking means "no confirmed owner" (ADR-0007 §5), so the sidecar must not
    /// still be holding the ALSA handle when we get there. Releasing it is what
    /// actually closes the capture fd: a hot-unplugged device leaves `alsasrc`
    /// PLAYING on a handle to a node the kernel has already deleted, which pins the
    /// dead substream for the life of the process and keeps the reconnected card
    /// from ever being metered again.
    ///
    /// A failed release is not escalated: `Unavailable` is already the fail-closed
    /// terminal, and it forbids a reopen without a fresh positive confirmation.
    fn release_parked_handle(&mut self) {
        if self.sidecar.is_open() {
            let _ = self.sidecar.close();
        }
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

    fn arm_deadline(&mut self, now: Instant) {
        self.deadline = self.machine.timeout().map(|d| now + d);
    }
}
