//! A lost microphone is followed by silence, with neither a hole nor an overlap between them.

use std::sync::OnceLock;

use super::*;

#[cfg(test)]
#[path = "loss_tests.rs"]
mod tests;

/// A PipeWire capture's own report that it ended. It comes within milliseconds of an unplug,
/// while the switch still holds silence from before the last sample.
#[derive(Default)]
pub(super) struct CaptureEnd {
    reported: AtomicBool,
    actuator: OnceLock<thread::Thread>,
}

impl CaptureEnd {
    pub(super) fn watch(self: &Arc<Self>, bridge: &gst::Pipeline) {
        let Some(bus) = bridge.bus() else { return };
        let end = Arc::clone(self);
        bus.set_sync_handler(move |_, message| {
            if matches!(
                message.view(),
                gst::MessageView::Error(_) | gst::MessageView::Eos(_)
            ) {
                end.reported.store(true, Ordering::Release);
                if let Some(actuator) = end.actuator.get() {
                    actuator.unpark();
                }
            }
            gst::BusSyncReply::Drop
        });
    }

    pub(super) fn take(&self) -> bool {
        self.reported.swap(false, Ordering::AcqRel)
    }

    /// Whether the actuator's next check is due: after `interval`, or at once when the capture
    /// ended. Retirement wakes the worker before joining it. An unrelated wake must neither
    /// advance the check nor start another full interval.
    pub(super) fn poll_due(&self, stop: &AtomicBool, interval: Duration) -> bool {
        self.actuator.get_or_init(thread::current);
        let deadline = Instant::now() + interval;
        while !stop.load(Ordering::Acquire) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.reported.load(Ordering::Acquire) {
                return true;
            }
            thread::park_timeout(remaining);
        }
        false
    }
}
