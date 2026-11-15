use std::sync::mpsc;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use super::{audio_bridge, Pipeline};

pub fn characterize() {
    gst::init().expect("GStreamer");
    let capture = Pipeline(gst::Pipeline::new());
    let source = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .property("samplesperbuffer", 480i32)
        .build()
        .unwrap();
    let clock = gst::SystemClock::obtain();
    let base = clock.time();
    capture.0.use_clock(Some(&clock));
    capture.0.set_start_time(gst::ClockTime::NONE);
    capture.0.set_base_time(base);
    let capture_sink =
        audio_bridge::attach_capture(&capture.0, &source, "characterization").unwrap();

    // The marker survives interaudio's PTS rewrite; a fresh program PTS is not sample age.
    let source_pad = capture_sink.static_pad("sink").unwrap();
    let marker_clock = clock.clone();
    let (delayed, delay_reached) = mpsc::sync_channel(1);
    source_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let now = marker_clock.time();
        let marker = i16::try_from(now.saturating_sub(base).mseconds() % 30_000).unwrap();
        let buffer = info.buffer_mut().unwrap().make_mut();
        for sample in buffer
            .map_writable()
            .unwrap()
            .as_mut_slice()
            .as_chunks_mut::<2>()
            .0
        {
            sample.copy_from_slice(&marker.to_le_bytes());
        }
        if now.saturating_sub(base) >= gst::ClockTime::from_seconds(5) {
            match delayed.try_send(()) {
                Ok(())
                | Err(mpsc::TrySendError::Full(()))
                | Err(mpsc::TrySendError::Disconnected(())) => {}
            }
        }
        gst::PadProbeReturn::Ok
    });
    capture.play();
    delay_reached
        .recv_timeout(Duration::from_secs(8))
        .expect("five seconds of capture buffers");

    let program = Pipeline(gst::Pipeline::new());
    let input = audio_bridge::program_source("characterization").unwrap();
    let sink = gstreamer_app::AppSink::builder()
        .sync(false)
        .max_buffers(2)
        .caps(
            &"audio/x-raw,format=S16LE,rate=48000,channels=2"
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .build();
    program.0.add_many([&input, sink.upcast_ref()]).unwrap();
    input.link(&sink).unwrap();
    program.play();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let age = loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "first non-silent sample deadline");
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_nseconds(
                u64::try_from(remaining.as_nanos()).unwrap(),
            ))
            .expect("program sample");
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let marker = map
            .as_slice()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
            .find(|marker| *marker != 0);
        if let Some(marker) = marker {
            break clock.time().saturating_sub(base).mseconds() - u64::try_from(marker).unwrap();
        }
    };
    println!(
        "C3 FAIL: first non-silent sample age_ms={age}, delayed_start_ms=5000, desired_max_ms=100"
    );
    assert!(
        (800..=1400).contains(&age),
        "current one-second hand-over changed: age_ms={age}"
    );
}
