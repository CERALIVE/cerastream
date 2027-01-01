//! Keep small capture timestamp excursions from repeatedly crossing videorate's
//! nearest-frame boundary. Never bridge a missing frame or discipline audio here.
use cerastream_core::graph::{properties::CheckedPropertyExt, GraphSpec};
use cerastream_ipc::error::EngineError;
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

fn rate(caps: &gst::CapsRef) -> Option<gst::Fraction> {
    let s = caps.structure(0)?;
    if !caps.is_fixed() || s.name() != "video/x-raw" {
        return None;
    }
    s.get::<gst::Fraction>("framerate")
        .ok()
        .filter(|r| r.numer() > 0)
}

#[derive(Default)]
struct Cadence {
    active_caps: Option<gst::Caps>,
    pending_caps: Option<gst::Caps>,
    rate: Option<gst::Fraction>,
    anchor: Option<gst::ClockTime>,
    frames: u64,
}

impl Cadence {
    fn adjust(&mut self, buffer: &mut gst::Buffer) {
        let Some(fps) = self.rate else { return };
        if buffer.flags().contains(gst::BufferFlags::GAP) {
            self.anchor = None;
            return;
        }
        let Some(pts) = buffer.pts() else {
            self.anchor = None;
            return;
        };
        if buffer
            .flags()
            .intersects(gst::BufferFlags::DISCONT | gst::BufferFlags::RESYNC)
        {
            self.anchor = None;
        }
        let Some(anchor) = self.anchor else {
            self.anchor = Some(pts);
            self.frames = 0;
            return;
        };
        let num = fps.numer() as u128;
        let second = 1_000_000_000 * fps.denom() as u128;
        let frame = self.frames + 1;
        let predict = |n: u64| anchor.nseconds() as u128 + (n as u128 * second + num / 2) / num;
        let predicted = predict(frame);
        // Re-anchor to the actual input on drift, jitter outside the budget,
        // or a discontinuity. No unbounded phase correction or catch-up.
        let tolerance = 500_000.min(second / num / 16);
        let adjusted = if predicted >= u64::MAX as u128
            || predicted.abs_diff(pts.nseconds() as u128) > tolerance
        {
            // An earlier forward correction can overtake the next frame in a burst.
            // A larger backward jump belongs to the source, not this correction.
            let previous = predict(self.frames);
            let raw = pts.nseconds() as u128;
            let restart = if previous > raw && previous - raw <= tolerance {
                gst::ClockTime::from_nseconds(previous as u64)
            } else {
                pts
            };
            self.anchor = Some(restart);
            self.frames = 0;
            restart
        } else {
            self.frames = frame;
            gst::ClockTime::from_nseconds(predicted as u64)
        };
        if adjusted != pts {
            let b = buffer.make_mut();
            if b.dts() == Some(pts) {
                b.set_dts(adjusted);
            }
            b.set_pts(adjusted);
        }
    }
}

/// A camera that joins a stream that runs already never fills in the time before its first picture.
pub(super) fn join(pipeline: &gst::Pipeline, leg: &[gst::Element]) -> Result<(), EngineError> {
    if pipeline.current_state() == gst::State::Null {
        return Ok(());
    }
    let mut own = leg.iter();
    let rate = own.find(|own| own.factory().is_some_and(|f| f.name() == "videorate"));
    rate.map_or(Ok(()), |rate| {
        rate.set_property_checked("skip-to-first", true)
            .map_err(super::capture_property_error)
    })
}

pub(super) fn install(
    element: &gst::Element,
    graph: &GraphSpec,
    index: usize,
) -> Result<(), EngineError> {
    let Some(output) = graph
        .links
        .iter()
        .find(|edge| edge.from == index)
        .and_then(|edge| graph.elements.get(edge.to))
        .filter(|e| e.factory == "capsfilter")
        .and_then(|e| e.props.iter().find(|(k, _)| k == "caps"))
        .and_then(|(_, value)| value.parse::<gst::Caps>().ok())
        .and_then(|caps| rate(&caps))
    else {
        return Ok(());
    };
    let pad = element
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("videorate missing sink".into()))?;
    let state = Mutex::new(Cadence::default());
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let mut state = state.lock();
            if let Some(event) = info.event() {
                match event.view() {
                    gst::EventView::Caps(caps) => state.pending_caps = Some(caps.caps_owned()),
                    gst::EventView::StreamStart(_) => *state = Cadence::default(),
                    gst::EventView::Segment(_) | gst::EventView::Gap(_) => state.anchor = None,
                    _ => {}
                }
            } else if let Some(buffer) = info.buffer_mut() {
                // Videorate can replay old and new caps between two pictures.
                // Only a format change at a buffer boundary starts a new epoch.
                if let Some(caps) = state
                    .pending_caps
                    .take()
                    .filter(|caps| state.active_caps.as_ref() != Some(caps))
                {
                    state.rate = rate(&caps).filter(|r| *r == output);
                    state.active_caps = Some(caps);
                    state.anchor = None;
                }
                state.adjust(buffer);
            }
            gst::PadProbeReturn::Ok
        },
    )
    .ok_or_else(|| EngineError::Internal("videorate cadence probe failed".into()))?;
    Ok(())
}

#[cfg(test)]
#[path = "tests/cadence.rs"]
mod tests;
