//! A timed-out release remains the director's single capture/encoder fence.

use super::{SharedPreviewLegState, IDLE_SUSPEND_TIMEOUT};
use cerastream_core::preview::PreviewSourceFailure;
use std::sync::Arc;
use std::time::Duration;

impl SharedPreviewLegState {
    pub(super) fn retire_idle(&mut self) {
        if let Some(idle) = self.take_idle() {
            // Every build is gated by poll_retiring, so there cannot be two owners.
            debug_assert!(self.retiring.is_none());
            self.retiring = Some(Arc::new(idle));
        }
    }

    pub(super) fn poll_retiring(&mut self) -> bool {
        let released = self
            .retiring
            .as_ref()
            .is_none_or(|idle| idle.stop_bounded(Duration::ZERO));
        if released {
            self.retiring = None;
            self.closed.done();
        }
        released
    }

    pub(super) fn release_idle(&mut self) -> bool {
        self.retire_idle();
        let released = self
            .retiring
            .as_ref()
            .is_none_or(|idle| idle.stop_bounded(IDLE_SUSPEND_TIMEOUT));
        if released {
            self.retiring = None;
            self.closed.done();
        }
        released
    }

    pub(super) fn release_failure(&mut self) -> Option<PreviewSourceFailure> {
        self.last_failure = Some(PreviewSourceFailure::DeviceBusy);
        self.last_failure
    }
}
