//! Expiring evidence from the egress worker, separate from accepted payload.

use std::sync::atomic::Ordering;

use cerastream_core::liveness::DEFAULT_STALL_MS;

use super::Session;

// This is a supervision deadline, not a dial timeout. The native operation
// includes stats, socket retirement and possibly DNS/multiple addresses, not just
// the single 3 s/6 s SRT handshake.
pub(super) const RECONNECT_IO_PROGRESS_MS: u64 = 30_000;

#[derive(Clone, Copy)]
pub(super) enum RetryProgress {
    RetryUntil(u64),
    FirstSendUntil(u64),
}

#[derive(Default)]
pub(super) struct ReconnectWatchdog {
    allowance: Option<(u64, RetryProgress)>,
}

impl ReconnectWatchdog {
    pub(super) fn clear(&mut self) {
        self.allowance = None;
    }

    pub(super) fn observe(&mut self, sends: u64, progress: RetryProgress) {
        // A handshake (or keeping the original socket) buys one finite handoff.
        // Only an accepted payload can earn a new allowance after that point.
        if let Some((previous, RetryProgress::FirstSendUntil(_))) = self.allowance {
            if previous == sends {
                return;
            }
        }
        self.allowance = Some((sends, progress));
    }

    fn progressing_at(&self, now_ms: u64) -> bool {
        self.allowance.is_some_and(|(_, progress)| match progress {
            RetryProgress::RetryUntil(until_ms) | RetryProgress::FirstSendUntil(until_ms) => {
                now_ms < until_ms
            }
        })
    }
}

impl Session {
    pub(super) fn cancel_reconnect(&mut self) {
        self.egress.reconnect_cancel.cancel();
        self.reconnect.end();
        self.reconnect_watchdog.clear();
        super::network::stop_redials(&self.pipeline);
    }

    pub(super) fn watchdog_healthy_at(&self, now_ms: u64) -> bool {
        if self.egress.terminal.load(Ordering::Acquire) {
            return false;
        }
        let sending = self.liveness.advancing_at(now_ms);
        match self.egress.ring.last_produced_ms() {
            // Keep the existing startup grace, but it never proves a producer
            // is active during a reconnect.
            None => sending && self.liveness.count() == 0,
            Some(last_ms) => {
                now_ms.saturating_sub(last_ms) < DEFAULT_STALL_MS
                    && (sending
                        || (self.reconnect_watchdog.progressing_at(now_ms)
                            && self.egress.reconnect_cancel.check().is_ok()))
            }
        }
    }
}
