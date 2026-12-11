//! Connect the muxed packets to the media that entered the fixture encoders.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug)]
pub(super) enum Media {
    Audio,
    Video,
}

impl Media {
    const fn units_per_second(self) -> u32 {
        match self {
            Self::Audio => 48_000,
            Self::Video => 30,
        }
    }
}

pub(super) struct OriginProbe {
    media: Media,
    raw: Arc<StreamTrace>,
    encoded: Arc<StreamTrace>,
}

#[derive(Default)]
struct StreamTrace {
    first: OnceLock<FirstBuffer>,
    count: AtomicUsize,
}

#[derive(Debug)]
struct FirstBuffer {
    offset: u64,
    running_pts: Option<gst::ClockTime>,
}

impl StreamTrace {
    fn install(pad: &gst::Pad) -> Result<Arc<Self>, String> {
        let trace = Arc::new(Self::default());
        let observed = Arc::clone(&trace);
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(buffer) = info.buffer() {
                if observed.count.fetch_add(1, Ordering::Relaxed) == 0 {
                    observed.first.get_or_init(|| FirstBuffer {
                        offset: buffer.offset(),
                        running_pts: pad
                            .sticky_event::<gst::event::Segment>(0)
                            .and_then(|event| {
                                event
                                    .segment()
                                    .downcast_ref::<gst::ClockTime>()?
                                    .to_running_time(buffer.pts())
                            }),
                    });
                }
            }
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(|| format!("could not attach trace to {}", pad.name()))?;
        Ok(trace)
    }
}

impl OriginProbe {
    pub(super) fn install(
        media: Media,
        encoder: &gst::Element,
        mux_sink: &gst::Pad,
    ) -> Result<Self, String> {
        let encoder_sink = encoder
            .static_pad("sink")
            .ok_or("encoder has no sink pad")?;
        Ok(Self {
            media,
            raw: StreamTrace::install(&encoder_sink)?,
            encoded: StreamTrace::install(mux_sink)?,
        })
    }

    pub(super) fn first_offset(&self) -> Option<u64> {
        let offset = self.raw.first.get()?.offset;
        (offset != u64::MAX).then_some(offset)
    }

    pub(super) fn expected_seconds(&self, packet_count: usize) -> Option<f64> {
        let input = self.raw.first.get()?;
        let encoded = self.encoded.first.get()?;
        let raw_count = self.raw.count.load(Ordering::Relaxed);
        let encoded_count = self.encoded.count.load(Ordering::Relaxed);
        // MP3 starts at the first input sample and repacketizes. x264 is
        // configured without frame reordering and must encode every input frame.
        // Check the first running PTS through both codecs (x264 shifts its
        // segment) and the number of packets through mux/demux. PTS validates
        // the correspondence, but is never the expected time used by the oracle.
        if input.running_pts.is_none()
            || input.running_pts != encoded.running_pts
            || encoded_count != packet_count
            || matches!(self.media, Media::Video) && raw_count != encoded_count
        {
            eprintln!(
                "{:?} packet correspondence failed: input {input:?} ({raw_count}), \
                 mux input {encoded:?} ({encoded_count}), ffprobe packets {packet_count}",
                self.media,
            );
            return None;
        }
        let offset = u32::try_from(self.first_offset()?).ok()?;
        Some(f64::from(offset) / f64::from(self.media.units_per_second()))
    }
}
