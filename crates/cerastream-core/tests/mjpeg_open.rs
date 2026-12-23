//! Substitute camera buffers, not the capture parser or normalization chain.
#![cfg(feature = "gst")]

use std::sync::{Arc, Mutex};

use cerastream_core::graph::{build_capture_leg, ElementSpec, LegNormalization, RealizedGraph};
use cerastream_core::sources::{spec::CameraMode, InputKind, SourceSpec};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSrc};

type Size = (u32, u32);
const WIDE: Size = (1920, 1080);
const TALL: Size = (1080, 1920);
const WAIT: gst::ClockTime = gst::ClockTime::from_seconds(2);

fn jpeg((w, h): Size) -> Vec<u8> {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", 1)
        .property_from_str("pattern", "black")
        .build()
        .unwrap();
    let enc = gst::ElementFactory::make("jpegenc").build().unwrap();
    let sink = AppSink::builder().sync(false).build();
    pipeline.add_many([&src, &enc, sink.upcast_ref()]).unwrap();
    src.link_filtered(
        &enc,
        &format!("video/x-raw,format=I420,width={w},height={h}")
            .parse::<gst::Caps>()
            .unwrap(),
    )
    .unwrap();
    enc.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let sample = sink.try_pull_sample(WAIT);
    pipeline.set_state(gst::State::Null).unwrap();
    sample
        .unwrap()
        .buffer()
        .unwrap()
        .map_readable()
        .unwrap()
        .to_vec()
}

fn dimensions(caps: &gst::CapsRef) -> Size {
    let s = caps.structure(0).unwrap();
    let dim = |key| u32::try_from(s.get::<i32>(key).unwrap()).unwrap();
    (dim("width"), dim("height"))
}

fn pts(index: usize) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(u64::try_from(index).unwrap() * 1_000_000_000 / 30)
}

fn replay(input: Size, output: Size, frames: Vec<Vec<u8>>) {
    let first_good = frames.len() - 2;
    let (parsed, sample) = open(input, output, frames);
    assert_eq!(parsed.len(), 2);
    for (i, (caps, timestamp)) in parsed.iter().enumerate() {
        assert_eq!(dimensions(caps), input);
        assert_eq!(
            caps.structure(0)
                .unwrap()
                .get::<&str>("interlace-mode")
                .unwrap(),
            "progressive"
        );
        assert_eq!(*timestamp, Some(pts(first_good + i)));
    }
    assert_eq!(dimensions(sample.unwrap().caps().unwrap()), output);
}

type Parsed = Vec<(gst::Caps, Option<gst::ClockTime>)>;

fn open(input: Size, output: Size, frames: Vec<Vec<u8>>) -> (Parsed, Option<gst::Sample>) {
    gst::init().unwrap();
    let camera = SourceSpec::build_camera(
        InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        },
        Some(CameraMode {
            size: input,
            rate: (30, 1),
        }),
    );
    let raw = format!(
        "video/x-raw,width={},height={},framerate=30/1",
        output.0, output.1
    );
    let mut leg = build_capture_leg(&camera, Some("jpegdec"), &LegNormalization::software(&raw));
    leg.elements[0] = ElementSpec::new("appsrc")
        .with_name("camera")
        .prop("format", "time");
    let end = leg.push(
        ElementSpec::new("appsink")
            .with_name("sink")
            .prop("sync", "false")
            .prop("wait-on-eos", "false"),
    );
    leg.link(end - 1, end);
    let graph = RealizedGraph::realize(&leg).unwrap();
    let pipeline = graph.pipeline();
    let src = pipeline
        .by_name("camera")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    src.set_caps(Some(
        &camera.elements[1]
            .prop_value("caps")
            .unwrap()
            .parse::<gst::Caps>()
            .unwrap(),
    ));
    let parser = pipeline
        .iterate_elements()
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.factory().unwrap().name() == "jpegparse")
        .unwrap();
    eprintln!(
        "core {:?}, jpegparse {}",
        gst::version(),
        parser.factory().unwrap().plugin().unwrap().version()
    );
    let parsed = Arc::new(Mutex::new(Vec::new()));
    let seen = parsed.clone();
    parser
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            seen.lock()
                .unwrap()
                .push((pad.current_caps().unwrap(), info.buffer().unwrap().pts()));
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    for (index, bytes) in frames.into_iter().enumerate() {
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        buffer.get_mut().unwrap().set_pts(pts(index));
        src.push_buffer(buffer).unwrap();
    }
    src.end_of_stream().unwrap();
    let message = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(WAIT, &[gst::MessageType::Error, gst::MessageType::Eos]);
    let sample = sink.try_pull_sample(gst::ClockTime::ZERO);
    pipeline.set_state(gst::State::Null).unwrap();
    let parsed = parsed.lock().unwrap();
    eprintln!("parsed {parsed:?}, sample={}", sample.is_some());
    if let gst::MessageView::Error(err) = message.expect("capture timed out").view() {
        panic!("{}: {:?}", err.error(), err.debug());
    }
    (parsed.clone(), sample)
}

fn recover(first: Vec<u8>, input: Size, output: Size) {
    let good = jpeg(input);
    replay(input, output, vec![first, good.clone(), good]);
}

#[test]
fn wrong_size_must_not_set_interlace_mode() {
    recover(jpeg((1280, 720)), WIDE, WIDE);
}

#[test]
fn stale_pair_must_not_reach_decoder_as_fields() {
    let stale = jpeg((1280, 720));
    let good = jpeg(WIDE);
    replay(WIDE, TALL, vec![stale.clone(), stale, good.clone(), good]);
}

#[test]
fn duplicate_sof_must_not_abort_open() {
    let mut bad = jpeg(WIDE);
    let at = bad.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    let len = usize::from(u16::from_be_bytes([bad[at + 2], bad[at + 3]]));
    bad.splice(at..at, bad[at..at + 2 + len].to_vec());
    recover(bad, WIDE, WIDE);
}

#[test]
fn malformed_sof_must_not_abort_open() {
    let mut bad = jpeg(WIDE);
    let at = bad.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    bad[at + 9] = 4; // Three component records, but four declared.
    recover(bad, WIDE, TALL);
}

#[test]
fn input_orientation_is_independent_of_output() {
    for (input, stale) in [(TALL, WIDE), (WIDE, TALL)] {
        for output in [WIDE, TALL] {
            recover(jpeg(stale), input, output);
        }
    }
}

#[test]
fn clean_probe_does_not_admit_truncated_buffers_on_live_reopen() {
    let good = jpeg(WIDE);
    replay(WIDE, WIDE, vec![good.clone(), good.clone()]);
    let (head, tail) = good.split_at(good.len() - 2);
    replay(
        WIDE,
        WIDE,
        vec![head.to_vec(), tail.to_vec(), good.clone(), good],
    );
}

#[test]
fn no_sample_when_every_buffer_is_invalid_or_wrong_size() {
    for bad in [
        vec![0xff, 0xd8, 0xff, 0xc0, 0, 1],
        jpeg((1280, 720)),
        jpeg((1920, 540)),
    ] {
        let (parsed, sample) = open(WIDE, WIDE, vec![bad; 60]);
        assert!(parsed.is_empty());
        assert!(sample.is_none());
    }
}

#[test]
fn metadata_markers_are_not_picture_boundaries() {
    let mut good = jpeg(TALL);
    good.splice(2..2, [0xff, 0xe2, 0, 8, 0xff, 0xc0, 0xff, 0xda, 0xff, 0xd9]);
    replay(TALL, TALL, vec![good, jpeg(TALL)]);
}

#[test]
fn bad_component_fields_do_not_poison_the_parser() {
    let good = jpeg(WIDE);
    let at = good.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    let mut frames = Vec::new();
    for (offset, value) in [(4, 0), (11, 0x51), (11, 0x15), (12, 4), (13, good[at + 10])] {
        let mut bad = good.clone();
        bad[at + offset] = value;
        frames.push(bad);
    }
    frames.extend([good.clone(), good]);
    replay(WIDE, WIDE, frames);
}

#[test]
fn a_later_size_change_is_left_to_the_running_parser() {
    let changed = (1280, 1080);
    let (parsed, sample) = open(WIDE, WIDE, vec![jpeg(WIDE), jpeg(changed)]);
    assert_eq!(parsed.len(), 2);
    assert_eq!(dimensions(&parsed[1].0), changed);
    assert!(sample.is_some());
}
