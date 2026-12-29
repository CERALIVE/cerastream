//! Map each replacement mux's local running time onto the original program clock.
use std::sync::{Arc, OnceLock};

use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};

// A failed trial can already have sent media. Carry the epoch with the live
// connection, not the last confirmed settings or the graph being restored.
#[derive(Clone, Default)]
pub(super) struct Timeline(Arc<OnceLock<(gst::Clock, gst::ClockTime)>>);

impl Timeline {
    pub(super) fn install(&self, pipeline: &gst::Pipeline) -> Result<(), EngineError> {
        let Some(mux) = pipeline.by_name("mux") else {
            // Transport-only sessions have no program.
            return Ok(());
        };
        let pipeline = pipeline.downgrade();
        let timeline = self.clone();
        let attach = move |pad: &gst::Pad| {
            let pipeline = pipeline.clone();
            let timeline = timeline.clone();
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
                if let Some(event) = info.event_mut() {
                    if let gst::EventView::Segment(segment) = event.view() {
                        let Some(pipeline) = pipeline.upgrade() else {
                            return gst::PadProbeReturn::Drop;
                        };
                        let Some(mapped) = timeline.map(&pipeline, segment.segment()) else {
                            gst::element_error!(
                                pipeline,
                                gst::StreamError::Mux,
                                ["Invalid program time on {}", pad.name()]
                            );
                            return gst::PadProbeReturn::Drop;
                        };
                        if mapped.upcast_ref() != segment.segment() {
                            *event = gst::event::Segment::builder(&mapped)
                                .seqnum(event.seqnum())
                                .running_time_offset(event.running_time_offset())
                                .build();
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            })
        };
        for pad in mux.sink_pads() {
            attach(&pad).ok_or_else(|| EngineError::Internal("cannot map program time".into()))?;
        }
        // Embedded network audio can request its mux pad after PLAYING.
        mux.connect_pad_added(move |mux, pad| {
            if pad.direction() == gst::PadDirection::Sink && attach(pad).is_none() {
                gst::element_error!(
                    mux,
                    gst::StreamError::Mux,
                    ["Cannot map embedded program time"]
                );
            }
        });
        Ok(())
    }

    // The playing base is available by the first segment, not at construction.
    // Move neither the buffers nor the pipeline clock: preview, source pacing
    // and signed audio delay all stay local. A real capture gap stays a gap.
    fn map(
        &self,
        pipeline: &gst::Pipeline,
        segment: &gst::Segment,
    ) -> Option<gst::FormattedSegment<gst::ClockTime>> {
        let mut mapped = segment.downcast_ref::<gst::ClockTime>()?.clone();
        let clock = pipeline.clock()?;
        let base = pipeline.base_time()?;
        let (first_clock, first) = self.0.get_or_init(|| (clock.clone(), base));
        if clock != *first_clock || mapped.rate() != 1.0 || mapped.applied_rate() != 1.0 {
            return None;
        }
        let elapsed = base.checked_sub(*first)?;
        mapped.set_base(mapped.base()?.checked_add(elapsed)?);
        Some(mapped)
    }
}
