use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_check::TestClock;

use super::alsa_drift;

#[path = "paired.rs"]
mod paired;

const RATE: u64 = 48_000;
const PACKET: gst::ClockTime = gst::ClockTime::from_mseconds(60);
const MIDPOINT: gst::ClockTime = gst::ClockTime::from_mseconds(480);
const LOSS: gst::ClockTime = gst::ClockTime::from_mseconds(200);
const OLD_END: u64 = RATE * 480 / 1000;
const NEW_ORIGIN: u64 = OLD_END + RATE * 200 / 1000;

struct Capture {
    pipeline: gst::Pipeline,
    source: gst::Pad,
    clock: TestClock,
    output: mpsc::Receiver<(gst::ClockTime, gst::ClockTime)>,
    segments: Arc<AtomicUsize>,
    pcm: mpsc::Receiver<gst::Buffer>,
}

impl Capture {
    fn new(start: gst::ClockTime) -> Self {
        Self::with_compensation(start, None)
    }

    fn with_compensation(start: gst::ClockTime, active_rate: Option<i32>) -> Self {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let clock = TestClock::with_start_time(start);
        pipeline.use_clock(Some(&clock));
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(gst::ClockTime::ZERO);
        // Push events and buffers synchronously through the real adapter.
        let identity = gst::ElementFactory::make("identity").build().unwrap();
        let source = identity.static_pad("src").unwrap();
        let adapter = alsa_drift::source(identity).unwrap();
        if let Some(active_rate) = active_rate {
            let bin = adapter.downcast_ref::<gst::Bin>().unwrap();
            let rate = bin
                .iterate_elements()
                .into_iter()
                .map(Result::unwrap)
                .find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.name() == "capssetter")
                })
                .unwrap();
            rate.set_property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", active_rate)
                    .build(),
            );
        }
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .property("sync", false)
            .build()
            .unwrap();
        let (tx, output) = mpsc::channel();
        let (pcm_tx, pcm) = mpsc::channel();
        let segments = Arc::new(AtomicUsize::new(0));
        let seen_segments = Arc::clone(&segments);
        sink.static_pad("sink").unwrap().add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(buffer) = info.buffer() {
                    pcm_tx.send(buffer.clone()).unwrap();
                    tx.send((buffer.pts().unwrap(), buffer.duration().unwrap()))
                        .unwrap();
                } else if info
                    .event()
                    .is_some_and(|event| event.type_() == gst::EventType::Segment)
                {
                    seen_segments.fetch_add(1, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            },
        );
        pipeline.add_many([&adapter, &sink]).unwrap();
        adapter.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let capture = Self {
            pipeline,
            source,
            clock,
            output,
            segments,
            pcm,
        };
        capture.event(gst::event::StreamStart::new("initial"));
        capture.caps("F32LE", RATE);
        capture.segment(gst::ClockTime::ZERO);
        capture
    }

    fn event(&self, event: gst::Event) {
        assert!(self.source.push_event(event));
    }

    fn caps(&self, format: &str, rate: u64) {
        let caps = format!("audio/x-raw,format={format},layout=interleaved,rate={rate},channels=2")
            .parse::<gst::Caps>()
            .unwrap();
        self.event(gst::event::Caps::new(&caps));
    }

    fn segment(&self, start: gst::ClockTime) {
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(start);
        segment.set_time(start);
        segment.set_base(start);
        self.event(gst::event::Segment::new(&segment));
    }

    fn packet(&self, pts: gst::ClockTime, offset: u64, rate: u64, discont: bool) {
        self.push(
            pts,
            offset,
            rate * PACKET.mseconds() / 1000,
            PACKET,
            discont,
        );
    }

    fn push(
        &self,
        pts: gst::ClockTime,
        offset: u64,
        frames: u64,
        duration: gst::ClockTime,
        discont: bool,
    ) {
        self.push_pcm(
            pts,
            offset,
            vec![0u8; usize::try_from(frames * 8).unwrap()],
            duration,
            discont,
        );
    }

    fn push_pcm(
        &self,
        pts: gst::ClockTime,
        offset: u64,
        bytes: Vec<u8>,
        duration: gst::ClockTime,
        discont: bool,
    ) {
        self.clock.set_time(pts + duration);
        self.push_pcm_on_clock(pts, offset, bytes, duration, discont);
    }

    fn push_pcm_on_clock(
        &self,
        pts: gst::ClockTime,
        offset: u64,
        bytes: Vec<u8>,
        duration: gst::ClockTime,
        discont: bool,
    ) {
        let frames = u64::try_from(bytes.len() / 8).unwrap();
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        let packet = buffer.get_mut().unwrap();
        packet.set_pts(pts);
        packet.set_duration(duration);
        packet.set_offset(offset);
        packet.set_offset_end(offset + frames);
        if discont {
            packet.set_flags(gst::BufferFlags::DISCONT);
        }
        self.source.push(buffer).unwrap();
    }

    fn seeded() -> Self {
        let capture = Self::new(gst::ClockTime::ZERO);
        for index in 0..8 {
            capture.packet(
                PACKET * index,
                RATE * PACKET.mseconds() * index / 1000,
                RATE,
                false,
            );
        }
        let output: Vec<_> = capture.output.try_iter().collect();
        assert_eq!(output.len(), 8);
        assert_eq!(output[7], (MIDPOINT - PACKET, PACKET));
        capture
    }

    fn assert_new_origin(&self, rate: u64) {
        self.packet(MIDPOINT, NEW_ORIGIN, rate, true);
        let output: Vec<_> = self.output.try_iter().collect();
        assert_eq!(output.len(), 1, "first intact packet did not arrive");
        assert_eq!(output[0].0, MIDPOINT, "offset origin invented a PCM gap");

        let offset = NEW_ORIGIN + rate * (PACKET + LOSS).mseconds() / 1000;
        self.packet(MIDPOINT + PACKET + LOSS, offset, rate, true);
        let mut end = output[0].0 + output[0].1;
        let output: Vec<_> = self.output.try_iter().collect();
        assert!(!output.is_empty(), "reported-loss packet did not arrive");
        let mut gaps = Vec::new();
        for (pts, duration) in output {
            if pts != end {
                gaps.push(pts - end);
            }
            end = pts + duration;
        }
        assert_eq!(gaps, [LOSS], "subsequent comparable loss was not preserved");
    }
}

fn time_for(frames: u64, rate: u64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds((frames * 1_000_000_000 + rate / 2) / rate)
}

#[test]
fn generated_packet_sequences_conserve_reported_loss() {
    let mut results = Vec::new();
    for rate in [24_000, 44_100, 48_000] {
        let normal = rate * 60 / 1000;
        let capture = Capture::new(gst::ClockTime::ZERO);
        capture.caps("F32LE", rate);
        let mut offset = 0;
        let mut lost = 0;
        // Start with the review witness (two 200 ms losses separated by 24 frames).
        // Then vary both the packet and gap sizes, including single lost frames.
        let packets = [(normal, 0), (24, rate / 5), (normal, rate / 5)]
            .into_iter()
            .chain([1, 8, 16, 32, 48, 97, normal].into_iter().enumerate().map(
                |(index, frames)| {
                    let missing = [1, 3, 0, 13, 25, 0, 2][index];
                    (frames, missing)
                },
            ));
        for (frames, missing) in packets {
            offset += missing;
            lost += missing;
            let pts = time_for(offset, rate);
            capture.push(
                pts,
                offset,
                frames,
                time_for(offset + frames, rate) - pts,
                missing != 0,
            );
            offset += frames;
        }
        capture.event(gst::event::Eos::new());
        assert_eq!(
            capture.segments.load(Ordering::Relaxed),
            1,
            "loss changed the downstream segment"
        );
        results.push((rate, total_pts_gap(&capture), time_for(lost, rate)));
    }
    assert!(
        results
            .iter()
            .all(|(_, actual, expected)| actual == expected),
        "reported loss (Hz, observed, expected): {results:?}"
    );
}

#[test]
fn reported_loss_on_a_short_packet_survives_a_flush_reset() {
    let capture = Capture::new(gst::ClockTime::ZERO);
    let rate = 24_000;
    capture.caps("F32LE", rate);
    capture.packet(gst::ClockTime::ZERO, 0, rate, false);
    let offset = rate * 260 / 1000;
    let pts = PACKET + LOSS;
    capture.push(pts, offset, 1, time_for(1, rate), true);
    capture.event(gst::event::FlushStart::new());
    capture.event(gst::event::FlushStop::new(false));
    let restart = pts + time_for(1, rate);
    capture.segment(restart);
    capture.packet(restart, 0, rate, true);
    capture.packet(restart + PACKET, rate * 60 / 1000, rate, false);
    capture.event(gst::event::Eos::new());
    assert_eq!(
        capture.segments.load(Ordering::Relaxed),
        2,
        "loss added a downstream segment"
    );
    assert_eq!(
        total_pts_gap(&capture),
        LOSS,
        "flush erased already reported loss"
    );
}

fn total_pts_gap(capture: &Capture) -> gst::ClockTime {
    let output: Vec<_> = capture.output.try_iter().collect();
    assert!(output.len() >= 3, "capture did not deliver PCM: {output:?}");
    output
        .windows(2)
        .map(|pair| {
            let previous_end = pair[0].0 + pair[0].1;
            assert!(
                pair[1].0 >= previous_end,
                "overlapping PCM at {previous_end}"
            );
            pair[1].0 - previous_end
        })
        .sum()
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[test]
fn new_segment_does_not_compare_offsets_across_origins() {
    let capture = Capture::seeded();
    capture.segment(MIDPOINT);
    capture.assert_new_origin(RATE);
}

#[test]
fn same_rate_caps_preserve_comparable_offsets() {
    let capture = Capture::seeded();
    capture.caps("S32LE", RATE);
    capture.packet(MIDPOINT, OLD_END, RATE, true);
    assert_eq!(capture.output.try_recv().unwrap(), (MIDPOINT, PACKET));
    capture.caps("F32LE", RATE);
    capture.packet(
        MIDPOINT + PACKET + LOSS,
        NEW_ORIGIN + RATE * PACKET.mseconds() / 1000,
        RATE,
        true,
    );
    assert_eq!(
        capture.output.try_recv().unwrap(),
        (MIDPOINT + PACKET + LOSS, PACKET),
        "same-rate caps hid reported 200 ms loss"
    );
}

#[test]
fn stream_start_does_not_compare_offsets_across_streams() {
    let capture = Capture::seeded();
    capture.event(gst::event::StreamStart::new("replacement"));
    capture.assert_new_origin(RATE);
}

#[test]
fn rate_change_establishes_a_new_sample_offset_baseline() {
    let capture = Capture::seeded();
    let new_rate = 24_000;
    capture.caps("F32LE", new_rate);
    capture.assert_new_origin(new_rate);
}

#[test]
fn flush_and_restart_establish_new_offset_baselines() {
    {
        let capture = Capture::seeded();
        capture.event(gst::event::FlushStart::new());
        capture.event(gst::event::FlushStop::new(false));
        // GStreamer discards the sticky segment on FLUSH_STOP.
        capture.segment(MIDPOINT);
        capture.assert_new_origin(RATE);
    }
    let replacement = Capture::new(MIDPOINT);
    replacement.assert_new_origin(RATE);
}
