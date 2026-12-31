//! Keep the PipeWire device and silence companion on one PCM timeline.

use super::*;
use gst::ClockTime as Time;

pub(super) fn install(switch: &gst::Element) -> Result<(), EngineError> {
    // fallbackswitch orders packet starts, not ends. Only its serialized
    // output knows what actually played, including an in-flight selection.
    let timeline = Mutex::new((Time::ZERO, None::<gst::Segment>));
    let mask = gst::PadProbeType::BUFFER
        | gst::PadProbeType::EVENT_DOWNSTREAM
        | gst::PadProbeType::EVENT_FLUSH;
    switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio switch has no src pad".into()))?
        .add_probe(mask, move |_, info| {
            let mut state = timeline.lock();
            let (end, segment) = &mut *state;
            // The switch replays sticky events from each selected pad.
            // Repeating the same segment drains a partial AAC frame.
            if let Some(event) = info.event() {
                match event.view() {
                    gst::EventView::FlushStop(_) => {
                        *end = Time::ZERO;
                        *segment = None;
                    }
                    gst::EventView::StreamStart(_) if segment.is_some() => {
                        return gst::PadProbeReturn::Handled;
                    }
                    gst::EventView::Segment(next) => {
                        if segment.as_ref() == Some(next.segment()) {
                            return gst::PadProbeReturn::Handled;
                        }
                        *segment = Some(next.segment().clone());
                    }
                    _ => {}
                }
            }
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            match splice(buffer, *end) {
                Some(next) => {
                    *end = next;
                    gst::PadProbeReturn::Ok
                }
                None => gst::PadProbeReturn::Drop,
            }
        })
        .ok_or_else(|| EngineError::Internal("cannot install audio switch splice".into()))?;
    Ok(())
}

fn splice(buffer: &mut gst::Buffer, previous_end: Time) -> Option<Time> {
    let pts = buffer.pts()?;
    let duration = buffer
        .duration()
        .or_else(|| Time::SECOND.mul_div_floor(u64::try_from(buffer.size() / 4).ok()?, 48_000))?;
    let end = pts.checked_add(duration)?;
    if pts >= previous_end {
        return Some(end);
    }
    // Both legs have DEFAULT_AUDIO_CAPS. Remove only the already-covered
    // stereo frames, preserving the original end and every following PTS.
    let overlap = previous_end - pts;
    let frames = overlap.nseconds().mul_div_round(48_000, 1_000_000_000)?;
    let bytes = usize::try_from(frames).ok()?.checked_mul(4)?;
    if end <= previous_end || bytes >= buffer.size() {
        return None;
    }
    let b = buffer.make_mut();
    b.resize(bytes..).ok()?;
    b.set_offset(b.offset().saturating_add(frames));
    b.set_pts(previous_end);
    if b.dts().is_some() {
        b.set_dts(previous_end);
    }
    b.set_duration(end - previous_end);
    // This join is now continuous. A DISCONT would flush the AAC encoder's
    // partial frame and restart its timestamp origin.
    b.unset_flags(gst::BufferFlags::DISCONT);
    Some(end)
}
