//! The systemd readiness/watchdog/stopping surface (ADR-0005).
//!
//! `cerastream.service` is `Type=notify`: the unit only becomes `active` once the
//! engine sends `READY=1`, it pets `WATCHDOG=1` while frames are produced, and it
//! sends `STOPPING=1` on graceful shutdown — the same contract as
//! `ceracoder.service`. The transport is the pure-Rust `sd-notify` crate (no
//! libsystemd C linkage), behind a [`Notifier`] trait so the supervised run loop
//! is testable with a recording fake.

use std::io;

/// A single service-state change reported to the service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `READY=1` — control plane bound and the daemon is healthy (an idle daemon
    /// is ready; readiness does not wait for a live stream — ADR-0005).
    Ready,
    /// `WATCHDOG=1` — liveness ping; withheld on a frame stall.
    Watchdog,
    /// `STOPPING=1` — graceful shutdown in progress.
    Stopping,
}

/// Sink for service-state notifications. Production talks to `$NOTIFY_SOCKET`;
/// tests substitute a recording fake.
pub trait Notifier {
    /// Report one state change. A no-op success when not supervised by systemd.
    fn notify(&self, state: State) -> io::Result<()>;
}

/// Production notifier backed by the `sd-notify` crate. When `$NOTIFY_SOCKET` is
/// unset (not supervised) `sd_notify::notify` is a harmless no-op.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemdNotifier;

impl Notifier for SystemdNotifier {
    fn notify(&self, state: State) -> io::Result<()> {
        let mapped = match state {
            State::Ready => sd_notify::NotifyState::Ready,
            State::Watchdog => sd_notify::NotifyState::Watchdog,
            State::Stopping => sd_notify::NotifyState::Stopping,
        };
        sd_notify::notify(&[mapped])
    }
}

/// The watchdog hardware-timeout the service manager armed, in microseconds, or
/// `None` when the unit has no `WatchdogSec` (or we are not supervised). Used to
/// cap the ping cadence to `WatchdogSec/2` (see [`crate::watchdog::ping_interval_ms`]).
#[must_use]
pub fn watchdog_usec() -> Option<u64> {
    sd_notify::watchdog_enabled()
        .map(|d| d.as_micros() as u64)
        .filter(|&usec| usec > 0)
}
