use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

#[derive(Default)]
pub(super) struct CaptureLoss {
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
        move |pad, info| {
            let mut loss = observed.lock();
            if let Some(buffer) = info.buffer() {
                loss.capture(pad, buffer);
            } else if info.event().is_some_and(|event| {
                matches!(
                    event.type_(),
                    gst::EventType::StreamStart | gst::EventType::Caps | gst::EventType::FlushStop
                )
            }) {
                *loss = CaptureLoss::default();
            }
            gst::PadProbeReturn::Ok
        },
    );
    Ok(loss)
}

impl CaptureLoss {
    fn capture(&mut self, pad: &gst::Pad, buffer: &gst::BufferRef) {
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
        let rate = pad
            .current_caps()
            .and_then(|caps| u64::try_from(caps.structure(0)?.get::<i32>("rate").ok()?).ok());
        if let Some(gap) = rate
            .filter(|rate| *rate > 0)
            .and_then(|rate| gst::ClockTime::SECOND.mul_div_round(missing, rate))
        {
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
