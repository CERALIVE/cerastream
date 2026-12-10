//! Track reported ring-buffer loss within one comparable capture offset epoch.
//! Stock ALSA can recover an XRUN without reporting skipped offsets; we do not infer that loss.

use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

const DRAIN_MARKER: &str = "cerastream-capture-loss-drain";

#[derive(Default)]
pub(super) struct CaptureLoss {
    rate: Option<u64>,
    end: Option<u64>,
    remainder: u128,
    pending: gst::ClockTime,
}

pub(super) fn track(
    source: &gst::Element,
    output: &gst::Element,
) -> Result<Arc<Mutex<CaptureLoss>>, EngineError> {
    let pad = source
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA capture has no src pad".into()))?;
    output
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("ALSA drift output has no sink pad".into()))?
        .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
            if info.event().is_some_and(|event| {
                event.type_() == gst::EventType::Segment
                    && event
                        .structure()
                        .is_some_and(|structure| structure.has_field(DRAIN_MARKER))
            }) {
                return gst::PadProbeReturn::Handled;
            }
            gst::PadProbeReturn::Ok
        });
    let loss = Arc::new(Mutex::new(CaptureLoss::default()));
    let observed = Arc::clone(&loss);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |pad, info| {
            if let Some(event) = info.event() {
                observed.lock().event(event);
            } else if let Some(buffer) = info.buffer() {
                if let Err(reason) = report_loss(pad, &observed, buffer) {
                    if let Some(source) = pad.parent_element() {
                        gst::element_error!(source, gst::StreamError::Failed, ("{reason}"));
                    }
                    return gst::PadProbeReturn::Drop;
                }
            }
            gst::PadProbeReturn::Ok
        },
    );
    Ok(loss)
}

fn report_loss(
    pad: &gst::Pad,
    loss: &Mutex<CaptureLoss>,
    buffer: &gst::BufferRef,
) -> Result<(), &'static str> {
    let Some(gap) = loss.lock().capture(buffer)? else {
        return Ok(());
    };
    // A private copy of the current segment makes both resamplers drain before
    // we credit the loss. No resumed packet has to produce a buffer or a flag.
    // This goes to the peer so it cannot reset the source offset baseline.
    let mut drain = pad
        .sticky_event::<gst::event::Segment>(0)
        .ok_or("ALSA capture loss without a TIME segment")?
        .copy();
    drain.make_mut().structure_mut().set(DRAIN_MARKER, true);
    let peer = pad.peer().ok_or("ALSA capture loss on an unlinked pad")?;
    if !peer.send_event(drain)
        && ![pad, &peer]
            .iter()
            .any(|pad| pad.pad_flags().contains(gst::PadFlags::FLUSHING))
    {
        return Err("ALSA capture loss could not drain resamplers");
    }
    // A flush may discard PCM in both filters, but not this confirmed loss.
    let mut loss = loss.lock();
    loss.pending = loss
        .pending
        .checked_add(gap)
        .ok_or("ALSA pending capture loss overflow")?;
    Ok(())
}

impl CaptureLoss {
    fn event(&mut self, event: &gst::EventRef) {
        match event.view() {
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
                self.rate = rate;
                self.remainder = u128::from(rate.unwrap_or(0) / 2);
            }
            gst::EventView::StreamStart(_)
            | gst::EventView::Segment(_)
            | gst::EventView::FlushStop(_) => {}
            _ => return,
        }
        // A new origin invalidates offset comparisons, not already counted frames.
        self.end = None;
    }

    fn capture(&mut self, buffer: &gst::BufferRef) -> Result<Option<gst::ClockTime>, &'static str> {
        let Some(rate) = self.rate else {
            return Ok(None);
        };
        let offset = buffer.offset();
        let end = buffer.offset_end();
        let valid_end = (offset < end && end != gst::format::Buffers::OFFSET_NONE).then_some(end);
        let prior_end = std::mem::replace(&mut self.end, valid_end);
        if valid_end.is_none() || !buffer.flags().contains(gst::BufferFlags::DISCONT) {
            return Ok(None);
        }
        let Some(missing) = prior_end
            .and_then(|prior| offset.checked_sub(prior))
            .filter(|missing| *missing > 0)
        else {
            return Ok(None);
        };
        // Round the total, not each packet's loss, so splitting a loss cannot
        // change the elapsed time. GstAudioBaseSrc offsets count capture frames.
        let numerator = u128::from(missing) * 1_000_000_000 + self.remainder;
        let rate = u128::from(rate);
        self.remainder = numerator % rate;
        let ns = u64::try_from(numerator / rate)
            .ok()
            .filter(|ns| *ns <= gst::ClockTime::MAX.nseconds())
            .ok_or("ALSA reported capture loss overflow")?;
        Ok(Some(gst::ClockTime::from_nseconds(ns)))
    }

    pub(super) fn take_pending(&mut self) -> Option<gst::ClockTime> {
        let pending = std::mem::replace(&mut self.pending, gst::ClockTime::ZERO);
        (pending != gst::ClockTime::ZERO).then_some(pending)
    }
}
