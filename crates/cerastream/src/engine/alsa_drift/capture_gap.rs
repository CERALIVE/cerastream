//! Track reported ring-buffer loss within one comparable capture offset epoch.
//! Stock ALSA can recover an XRUN without reporting skipped offsets; we do not infer that loss.

use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

#[derive(Default)]
pub(super) struct CaptureLoss {
    rate: Option<u64>,
    end: Option<u64>,
    captured: Option<(gst::ClockTime, gst::ClockTime)>,
    normalized: Option<gst::ClockTime>,
}

pub(super) fn track(source: &gst::Element) -> Result<Arc<Mutex<CaptureLoss>>, EngineError> {
    let pad = source
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA capture has no src pad".into()))?;
    let loss = Arc::new(Mutex::new(CaptureLoss::default()));
    let observed = Arc::clone(&loss);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |_, info| {
            let mut loss = observed.lock();
            if let Some(buffer) = info.buffer() {
                loss.capture(buffer);
            } else if let Some(event) = info.event() {
                loss.event(event);
            }
            gst::PadProbeReturn::Ok
        },
    );
    Ok(loss)
}

impl CaptureLoss {
    fn event(&mut self, event: &gst::EventRef) {
        let rate = match event.view() {
            gst::EventView::Caps(caps) => {
                let rate = caps
                    .caps()
                    .structure(0)
                    .and_then(|caps| u64::try_from(caps.get::<i32>("rate").ok()?).ok())
                    .filter(|rate| *rate != 0);
                // Format/layout changes at the same rate don't change the offset units.
                if rate.is_some() && rate == self.rate {
                    return;
                }
                rate
            }
            gst::EventView::StreamStart(_)
            | gst::EventView::Segment(_)
            | gst::EventView::FlushStop(_) => self.rate,
            _ => return,
        };
        // Never carry the prior offset or an in-flight loss across a new epoch.
        *self = Self {
            rate,
            ..Self::default()
        };
    }

    fn capture(&mut self, buffer: &gst::BufferRef) {
        let Some(rate) = self.rate else { return };
        let offset = buffer.offset();
        let end = buffer.offset_end();
        let valid_end = (offset < end && end != gst::format::Buffers::OFFSET_NONE).then_some(end);
        let prior_end = std::mem::replace(&mut self.end, valid_end);
        if valid_end.is_none() || !buffer.flags().contains(gst::BufferFlags::DISCONT) {
            return;
        }
        let Some(start) = buffer.pts() else { return };
        let Some(missing) = prior_end
            .and_then(|prior| offset.checked_sub(prior))
            .filter(|missing| *missing > 0)
        else {
            return;
        };
        // GstAudioBaseSrc reports dropped ring-buffer frames in the source offsets.
        if let Some(gap) = gst::ClockTime::SECOND.mul_div_round(missing, rate) {
            self.captured = Some((start, gap));
        }
    }

    pub(super) fn normalize(&mut self, buffer: &gst::BufferRef) {
        // The first resampler can drain old PCM before it emits the buffer at this PTS.
        if let Some((start, gap)) = self.captured {
            if buffer.pts() == Some(start) && buffer.flags().contains(gst::BufferFlags::DISCONT) {
                self.captured = None;
                self.normalized = Some(gap);
            }
        }
    }

    pub(super) fn output(&mut self, buffer: &gst::BufferRef) -> Option<gst::ClockTime> {
        // Only the new output carries DISCONT; a drain belongs to the old timeline.
        if buffer.flags().contains(gst::BufferFlags::DISCONT) && buffer.size() != 0 {
            self.normalized.take()
        } else {
            None
        }
    }
}
