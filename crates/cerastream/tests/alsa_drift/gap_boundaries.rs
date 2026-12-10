use std::sync::mpsc;

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_check::TestClock;

use super::alsa_drift;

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
}

impl Capture {
    fn new(start: gst::ClockTime) -> Self {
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
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .property("sync", false)
            .build()
            .unwrap();
        let (tx, output) = mpsc::channel();
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let buffer = info.buffer().unwrap();
                tx.send((buffer.pts().unwrap(), buffer.duration().unwrap()))
                    .unwrap();
                gst::PadProbeReturn::Ok
            });
        pipeline.add_many([&adapter, &sink]).unwrap();
        adapter.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let capture = Self {
            pipeline,
            source,
            clock,
            output,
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
        let frames = rate * PACKET.mseconds() / 1000;
        let mut buffer =
            gst::Buffer::from_mut_slice(vec![0u8; usize::try_from(frames * 8).unwrap()]);
        let packet = buffer.get_mut().unwrap();
        packet.set_pts(pts);
        packet.set_duration(PACKET);
        packet.set_offset(offset);
        packet.set_offset_end(offset + frames);
        if discont {
            packet.set_flags(gst::BufferFlags::DISCONT);
        }
        self.clock.set_time(pts + PACKET);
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
