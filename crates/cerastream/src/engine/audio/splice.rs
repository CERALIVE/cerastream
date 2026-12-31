//! Keep the device and silence companion on one PCM timeline.

use super::*;
use gst::ClockTime as Time;

#[derive(Default)]
struct Timeline {
    end: Option<Time>,
    segment: Option<gst::Segment>,
    switching: bool,
}

pub(super) fn install(switch: &gst::Element) -> Result<(), EngineError> {
    // fallbackswitch orders packet starts, not ends. Only its serialized
    // output knows what actually played, including an in-flight selection.
    let timeline = Mutex::new(Timeline::default());
    let mask = gst::PadProbeType::BUFFER
        | gst::PadProbeType::EVENT_DOWNSTREAM
        | gst::PadProbeType::EVENT_FLUSH;
    switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio switch has no src pad".into()))?
        .add_probe(mask, move |_, info| {
            let mut state = timeline.lock();
            // The switch replays sticky events from each selected pad.
            // Repeating the same segment drains a partial AAC frame.
            if let Some(event) = info.event() {
                match event.view() {
                    gst::EventView::FlushStop(_) => *state = Timeline::default(),
                    gst::EventView::StreamStart(_) if state.segment.is_some() => {
                        state.switching = true;
                        return gst::PadProbeReturn::Handled;
                    }
                    gst::EventView::Segment(next) => {
                        if state.segment.as_ref() == Some(next.segment()) {
                            return gst::PadProbeReturn::Handled;
                        }
                        state.segment = Some(next.segment().clone());
                    }
                    _ => {}
                }
            }
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            match splice(buffer, &state) {
                Some(next) => {
                    state.end = Some(next);
                    state.switching = false;
                    gst::PadProbeReturn::Ok
                }
                None => gst::PadProbeReturn::Drop,
            }
        })
        .ok_or_else(|| EngineError::Internal("cannot install audio switch splice".into()))?;
    Ok(())
}

fn splice(buffer: &mut gst::Buffer, state: &Timeline) -> Option<Time> {
    let pts = buffer.pts()?;
    let duration = buffer
        .duration()
        .or_else(|| Time::SECOND.mul_div_floor(u64::try_from(buffer.size() / 4).ok()?, 48_000))?;
    let end = pts.checked_add(duration)?;
    let Some(previous_end) = state.end else {
        return Some(end);
    };
    if end <= previous_end {
        // One silence packet can cover more than one ALSA packet.
        return None;
    }
    // The selector orders starts. Its first packet on the other leg can
    // also leave a hole of up to one silence quantum. Don't fill outages.
    let frames = pts
        .nseconds()
        .abs_diff(previous_end.nseconds())
        .mul_div_round(48_000, 1_000_000_000)?;
    if pts >= previous_end && (!state.switching || frames > 1024) {
        return Some(end);
    }
    let bytes = usize::try_from(frames).ok()?.checked_mul(4)?;
    let b = buffer.make_mut();
    if pts < previous_end {
        if bytes >= b.size() {
            return None;
        }
        b.resize(bytes..).ok()?;
        b.set_offset(b.offset().saturating_add(frames));
    } else if bytes != 0 {
        b.prepend_memory(gst::Memory::from_mut_slice(vec![0u8; bytes]));
        if b.offset() != u64::MAX {
            b.set_offset(b.offset().saturating_sub(frames));
        }
    }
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
