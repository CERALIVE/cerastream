//! Keep a device's empty opening packets out of the AAC encoder. Never
//! wait for a signal indefinitely or gate quiet passages after startup.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use gst::ClockTime as Time;
use gstreamer_base::{prelude::AggregatorExtManual, Aggregator};

// A delayed leg can reach a live mixer before its undelayed neighbour.
// Seed the track position before the offset and the independent queues.
// FIRST can still pick an earlier stamp, but not a future one.
pub(super) fn anchor(
    delay: &gst::Element,
    mixer: &gst::Element,
    origin: Arc<std::sync::Once>,
) -> Result<(), EngineError> {
    let mixer = mixer
        .downcast_ref::<Aggregator>()
        .ok_or_else(|| EngineError::Internal("audio mixer is not an aggregator".into()))?
        .downgrade();
    graph::sink_pad(delay)?
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some((start, _)) = info.buffer().and_then(|b| graph::running_span(pad, b)) {
                origin.call_once(|| {
                    if let Some(mixer) = mixer.upgrade() {
                        mixer.set_position(Time::from_nseconds(start));
                    }
                });
            }
            gst::PadProbeReturn::Remove
        })
        .ok_or_else(|| EngineError::Internal("cannot anchor mix startup".into()))?;
    Ok(())
}

pub(super) fn install(output: &gst::Pad) -> Result<(), EngineError> {
    // At most the capture bridge's 100 ms queue, in 48 kHz stereo frames.
    let remaining = AtomicUsize::new(4800);
    output
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Remove;
            };
            let limit = remaining.load(Ordering::Relaxed);
            let Some(skip) = leading_zeros(buffer, limit) else {
                return gst::PadProbeReturn::Remove;
            };
            if skip * 4 == buffer.size() && skip != 0 {
                remaining.store(limit - skip, Ordering::Relaxed);
                return gst::PadProbeReturn::Drop;
            }
            trim(buffer, skip);
            gst::PadProbeReturn::Remove
        })
        .ok_or_else(|| EngineError::Internal("cannot observe mix startup".into()))?;
    Ok(())
}

fn leading_zeros(buffer: &gst::BufferRef, limit: usize) -> Option<usize> {
    let bytes = buffer.map_readable().ok()?;
    Some(
        bytes
            .as_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .take(limit)
            .take_while(|frame| **frame == [0; 4])
            .count(),
    )
}

fn trim(buffer: &mut gst::Buffer, skip: usize) {
    let (Some(pts), Some(duration)) = (buffer.pts(), buffer.duration()) else {
        return;
    };
    // The first PTS can fall between sample boundaries. Anchor the
    // retained frames to the mixer's next boundary, never rebase them.
    let frames = buffer.size() / 4 - skip;
    let Some(kept) = Time::SECOND.mul_div_floor(frames as u64, 48_000) else {
        return;
    };
    let Some(start) = (pts + duration).checked_sub(kept) else {
        return;
    };
    let b = buffer.make_mut();
    if skip != 0 && b.resize(skip * 4..).is_err() {
        return;
    }
    b.set_pts(start);
    if b.dts().is_some() {
        b.set_dts(start);
    }
    b.set_duration(kept);
    b.set_offset(b.offset().saturating_add(skip as u64));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_keeps_the_first_sample_on_either_channel_and_all_later_silence() {
        gst::init().unwrap();
        for channel in [None, Some(0), Some(2)] {
            let output = gst::Pad::new(gst::PadDirection::Src);
            let (tx, rx) = std::sync::mpsc::channel();
            let sink = gst::Pad::builder(gst::PadDirection::Sink)
                .chain_function(move |_, _, b| {
                    tx.send(b).unwrap();
                    Ok(gst::FlowSuccess::Ok)
                })
                .build();
            output.link(&sink).unwrap();
            output.set_active(true).unwrap();
            sink.set_active(true).unwrap();
            install(&output).unwrap();
            assert!(output.push_event(gst::event::StreamStart::new("mix")));
            assert!(output.push_event(gst::event::Segment::new(
                &gst::FormattedSegment::<Time>::new()
            )));
            for i in 0..12 {
                let mut pcm = vec![0u8; 480 * 4];
                if let Some(byte) = channel {
                    if i == 2 {
                        pcm[240 * 4 + byte] = 1;
                    }
                }
                let mut b = gst::Buffer::from_mut_slice(pcm);
                let buf = b.make_mut();
                buf.set_pts(Time::from_mseconds(90 + i * 10));
                buf.set_duration(Time::from_mseconds(10));
                buf.set_offset(i * 480);
                output.push(b).unwrap();
            }
            let first = rx.try_recv().unwrap();
            let start = if let Some(byte) = channel {
                assert_eq!(first.map_readable().unwrap().as_slice()[byte], 1);
                assert_eq!(first.size(), 240 * 4);
                assert_eq!(first.offset(), 1200);
                assert_eq!(first.duration(), Some(Time::from_mseconds(5)));
                115
            } else {
                assert_eq!(first.size(), 480 * 4);
                190
            };
            assert_eq!(first.pts(), Some(Time::from_mseconds(start)));
            let rest: Vec<_> = rx.try_iter().collect();
            assert_eq!(rest.len(), if channel.is_some() { 9 } else { 1 });
            assert!(rest.iter().all(|b| b.size() == 480 * 4));
            assert_eq!(rest.last().unwrap().pts(), Some(Time::from_mseconds(200)));
        }
    }
}
