use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use super::{audio_bridge, Pipeline};

pub fn characterize() {
    gst::init().expect("GStreamer");
    let program = Pipeline(gst::Pipeline::new());
    audio_bridge::fix_clock(&program.0);
    let input = audio_bridge::program_source(&program.0, "characterization").unwrap();
    let capture = Pipeline(gst::Pipeline::new());
    let source = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .property("samplesperbuffer", 480i32)
        .build()
        .unwrap();
    let clock = gst::SystemClock::obtain();
    let base = program.0.base_time().unwrap();
    capture.0.use_clock(Some(&clock));
    capture.0.set_start_time(gst::ClockTime::NONE);
    capture.0.set_base_time(base);
    let (capture_sink, ready) = audio_bridge::attach_capture(&capture.0, &source, &input).unwrap();

    // PCM markers witness sample age independently of any downstream PTS change.
    let source_pad = capture_sink.static_pad("sink").unwrap();
    let marker_clock = clock.clone();
    let (delayed, delay_reached) = mpsc::sync_channel(1);
    let first = ready.clone();
    let (seen, before_callback) = mpsc::channel();
    source_pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        seen.send(first.load(Ordering::Acquire)).unwrap();
        gst::PadProbeReturn::Remove
    });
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
    assert!(!before_callback
        .recv_timeout(Duration::from_secs(2))
        .unwrap());
    delay_reached
        .recv_timeout(Duration::from_secs(8))
        .expect("five seconds of capture buffers");
    assert!(ready.load(Ordering::Acquire));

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
    let first_age = loop {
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
            break (clock.time().saturating_sub(base).mseconds() + 30_000
                - u64::try_from(marker).unwrap())
                % 30_000;
        }
    };
    println!(
        "C3 first non-silent sample age_ms={first_age}, delayed_start_ms=5000, desired_max_ms=100"
    );
    assert!(
        first_age <= 100,
        "stale delayed-start audio: age_ms={first_age}, max_ms=100"
    );
    let steady_end = std::time::Instant::now() + Duration::from_secs(60);
    let mut max_age = 0;
    let mut samples = 0;
    while std::time::Instant::now() < steady_end {
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .expect("steady program delivery");
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let now = clock.time().saturating_sub(base).mseconds();
        for bytes in map.as_slice().as_chunks::<2>().0 {
            let marker = i16::from_le_bytes(*bytes);
            if marker != 0 {
                let age = (now + 30_000 - u64::try_from(marker).unwrap()) % 30_000;
                max_age = max_age.max(age);
                samples += 1;
            }
        }
        assert!(
            max_age <= 50,
            "stale steady audio: age_ms={max_age}, max_ms=50"
        );
    }
    assert!(
        samples >= 48_000 * 60,
        "steady measurement requires delivered PCM"
    );
    println!("C3 PASS: steady_max_age_ms={max_age}, steady_seconds=60, samples={samples}");
}

pub fn reject_stale_preroll() {
    gst::init().expect("GStreamer");
    let program = Pipeline(gst::Pipeline::new());
    let clock = gst::SystemClock::obtain();
    program.0.use_clock(Some(&clock));
    program.0.set_start_time(gst::ClockTime::NONE);
    let base = clock.time().saturating_sub(gst::ClockTime::from_seconds(5));
    program.0.set_base_time(base);
    let input = audio_bridge::program_source(&program.0, "preroll").unwrap();
    let output = gstreamer_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .build();
    program.0.add_many([&input, output.upcast_ref()]).unwrap();
    input.link(&output).unwrap();
    let (drained, queue_empty) = mpsc::sync_channel(1);
    input
        .clone()
        .downcast::<gstreamer_app::AppSrc>()
        .unwrap()
        .set_callbacks(
            gstreamer_app::AppSrcCallbacks::builder()
                .need_data(move |_, _| {
                    let _ = drained.try_send(());
                })
                .build(),
        );
    program
        .0
        .set_state(gst::State::Paused)
        .expect("live PAUSED");

    let capture = Pipeline(gst::Pipeline::new());
    let caps = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved"
        .parse::<gst::Caps>()
        .unwrap();
    let source = gstreamer_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .caps(&caps)
        .build();
    let (sink, _) = audio_bridge::attach_capture(&capture.0, source.upcast_ref(), &input).unwrap();
    let (send, receive) = mpsc::channel();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            send.send(()).unwrap();
            gst::PadProbeReturn::Ok
        });
    capture.play();
    let mut stale = gst::Buffer::from_mut_slice(1i16.to_le_bytes().repeat(960));
    stale
        .get_mut()
        .unwrap()
        .set_pts(clock.time().saturating_sub(base) - gst::ClockTime::from_mseconds(300));
    stale
        .get_mut()
        .unwrap()
        .set_duration(gst::ClockTime::from_mseconds(10));
    source.push_buffer(stale).unwrap();
    receive
        .recv_timeout(Duration::from_secs(2))
        .expect("stale capture delivery");
    program.play();
    queue_empty
        .recv_timeout(Duration::from_secs(2))
        .expect("receiver drained pre-roll");
    let fresh_pts = clock.time().saturating_sub(base);
    let mut fresh = gst::Buffer::from_mut_slice(2i16.to_le_bytes().repeat(960));
    fresh.get_mut().unwrap().set_pts(fresh_pts);
    fresh
        .get_mut()
        .unwrap()
        .set_duration(gst::ClockTime::from_mseconds(10));
    source.push_buffer(fresh).unwrap();
    let sample = output
        .try_pull_sample(gst::ClockTime::from_seconds(2))
        .expect("fresh capture crosses the delayed receiver");
    let buffer = sample.buffer().unwrap();
    let age = clock
        .time()
        .saturating_sub(base)
        .saturating_sub(buffer.pts().unwrap());
    println!(
        "C3 stale-preroll control: delivered_age_ms={}",
        age.mseconds()
    );
    assert!(
        age <= gst::ClockTime::from_mseconds(100),
        "stale pre-roll delivered: {age}"
    );
    assert_eq!(
        buffer.pts(),
        Some(fresh_pts),
        "capture PTS must survive the bridge"
    );
    assert_eq!(
        buffer.map_readable().unwrap().as_slice(),
        2i16.to_le_bytes().repeat(960)
    );
}
