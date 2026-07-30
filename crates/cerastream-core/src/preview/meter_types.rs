//! The always-on meter's device seam and value types (ADR-0007): the single-open
//! [`MeterSidecar`] handle the lease arbitrates, the confirmed-owner /
//! unavailable-reason mirrors of the wire enums, and the [`MeterObservation`] the
//! host hands to the IPC layer.
//!
//! Split out of [`super::audio_meter`] so that module holds only the host's
//! behaviour; every name here is re-exported from it, so import paths are unchanged.

use super::audio_lease::{MeterSource, StartFailure};
use super::levels::AudioLevel;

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
    /// Whether the sidecar reported a fatal device error since the last call
    /// (draining it). An `alsasrc` whose device node is removed posts an ERROR on
    /// its own bus, so this is the in-band "the device is gone" signal — it arrives
    /// without waiting for the 1 s `/proc/asound` presence poll to withdraw the
    /// card. Defaults to `false` for fakes that model no error path.
    fn take_device_error(&mut self) -> bool {
        false
    }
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

pub(super) fn owner_of(source: MeterSource) -> Option<MeterOwner> {
    match source {
        MeterSource::Sidecar => Some(MeterOwner::Sidecar),
        MeterSource::StreamingLeg => Some(MeterOwner::Streaming),
        MeterSource::Unavailable => None,
    }
}

pub(super) fn reason_of(failure: StartFailure) -> UnavailableReason {
    match failure {
        StartFailure::DeviceBusy => UnavailableReason::DeviceBusy,
        StartFailure::StartFailed => UnavailableReason::Handoff,
    }
}
