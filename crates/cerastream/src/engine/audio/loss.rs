//! A lost microphone is followed by silence, with neither a hole nor an overlap between them.

use std::sync::OnceLock;

use gstreamer_audio as gst_audio;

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

/// Joins the legs without a seam in the encoded track. They start their buffers at different
/// moments, so the first ones after a switch reach back into what the other leg already sent:
/// cut that off. The switch also repeats its segment then, and for each one an encoder pads the
/// packet it is filling: a segment that the next element has goes no further.
pub(super) fn join_legs(output: &gst::Pad) {
    output.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |pad, info| {
        let Some(gst::EventView::Segment(next)) = info.event().map(|event| event.view()) else {
            return gst::PadProbeReturn::Ok;
        };
        let peer = pad.peer();
        let known = peer.and_then(|peer| peer.sticky_event::<gst::event::Segment>(0));
        if known.is_none_or(|known| known.segment() != next.segment()) {
            return gst::PadProbeReturn::Ok;
        }
        // One that is only dropped counts as not received, and comes again before each buffer.
        info.take_event();
        gst::PadProbeReturn::Handled
    });
    let sent = Mutex::new((gst::FormattedSegment::<gst::ClockTime>::new(), false));
    output.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buffer) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        let (rest, joining) = &mut *sent.lock();
        *joining |= buffer.flags().contains(gst::BufferFlags::DISCONT);
        if *joining {
            // Both legs are normalized to interleaved S16LE stereo at 48 kHz.
            let cut = gst_audio::audio_buffer_clip(buffer.clone(), rest.upcast_ref(), 48_000, 4);
            let Some(cut) = cut else {
                return gst::PadProbeReturn::Drop;
            };
            *buffer = cut;
            *joining = false;
        }
        if let Some(end) = buffer.pts().zip(buffer.duration()).map(|(pts, d)| pts + d) {
            rest.set_start(end);
        }
        gst::PadProbeReturn::Ok
    });
}
