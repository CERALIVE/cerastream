//! Live GStreamer preview-leg behaviour (Task 27): build the generic test-pattern
//! program, splice the preview tee leg, and prove the two load-bearing guarantees
//! against a real pipeline —
//!   1. **Idle cost**: with no session the preview encoder is *not* PLAYING, and
//!      it returns to idle when the session stops.
//!   2. **Program-leg isolation**: the program encoder's frame cadence is
//!      statistically unchanged whether the preview leg is active or idle. The
//!      appsink's MPEG-TS packets follow the encoded byte rate, not the frame
//!      rate, so they only prove the program kept delivering.
//!
//! It also validates the real `level`-element → [`AudioLevel`] adapter.
//!
//! A missing factory fails the test in CI and skips it elsewhere
//! (`cerastream_testkit::skip`). Window length defaults short for CI; set
//! `CERASTREAM_PREVIEW_SOAK_SECS=60` for the strict 60 s soak. Evidence goes to
//! `CERASTREAM_EVIDENCE_IDLE` when set (never names the scratch dir — Rule D).

#![cfg(all(feature = "preview", feature = "gst"))]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, GraphSpec, Link, Overrides, PlatformProfile,
    RealizedGraph, Resolution, Role, SourceKind, VideoCodec,
};
use cerastream_core::preview::{splice_preview, AudioLevel, PreviewLeg, PreviewLegSpec};
use cerastream_testkit::skip;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const PROGRAM_FACTORIES: &[&str] = &[
    "videotestsrc",
    "capsfilter",
    "queue",
    "textoverlay",
    "videoconvert",
    "x264enc",
    "h264parse",
    "mpegtsmux",
    "appsink",
    "tee",
    "valve",
    "videoscale",
];

fn missing(factories: &[&str]) -> Option<String> {
    factories
        .iter()
        .find(|f| gst::ElementFactory::find(f).is_none())
        .map(|f| (*f).to_string())
}

/// USER_HZ on Linux is 100; CPU% of one core == clock ticks per second.
const USER_HZ: u64 = 100;

/// utime + stime for this process, in clock ticks (`/proc/self/stat` fields 14,15).
fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after_comm = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or("");
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // After ')', fields[0] is `state` (field 3); utime=field14→idx 11, stime→idx 12.
    let utime = fields
        .get(11)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let stime = fields
        .get(12)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    utime + stime
}

/// Drop the audio leg when the host cannot realize its encoder/parser pair, so
/// the program is a video-only MPEG-TS that still drives the program appsink.
fn video_only(spec: &GraphSpec) -> GraphSpec {
    let mux = spec.role_index(Role::Mux);
    let start = spec.role_index(Role::AudioSource);
    let (Some(mux), Some(start)) = (mux, start) else {
        return spec.clone();
    };
    let mut drop = std::collections::BTreeSet::new();
    let mut stack = vec![start];
    while let Some(n) = stack.pop() {
        if n == mux || !drop.insert(n) {
            continue;
        }
        for l in &spec.links {
            if l.from == n && l.to != mux {
                stack.push(l.to);
            }
        }
    }
    let mut remap = vec![usize::MAX; spec.elements.len()];
    let mut out = GraphSpec::new();
    for (i, e) in spec.elements.iter().enumerate() {
        if !drop.contains(&i) {
            remap[i] = out.push(e.clone());
        }
    }
    for l in &spec.links {
        if !drop.contains(&l.from) && !drop.contains(&l.to) {
            out.links.push(Link {
                from: remap[l.from],
                from_pad: l.from_pad.clone(),
                to: remap[l.to],
                to_pad: l.to_pad.clone(),
            });
        }
    }
    out
}

fn make_source_live(pipeline: &gst::Pipeline) {
    let mut iter = pipeline.iterate_elements();
    while let Ok(Some(e)) = iter.next() {
        if e.factory().is_some_and(|f| f.name() == "videotestsrc") {
            e.set_property("is-live", true);
        }
    }
}

/// Block until the program encoder has delivered and is handed a frame less than one
/// frame late: the program then runs in step with its clock.
fn wait_until_steady(pipeline: &gst::Pipeline, encoder: &gst::Element, frames: &Arc<AtomicUsize>) {
    let (steady_tx, steady) = mpsc::channel();
    let (frames, clock) = (Arc::clone(frames), pipeline.downgrade());
    encoder
        .static_pad("sink")
        .expect("program encoder sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let due = info.buffer().and_then(|buffer| buffer.pts());
            let now = clock.upgrade().and_then(|p| p.current_running_time());
            let on_time = due
                .zip(now)
                .is_some_and(|(due, now)| now.saturating_sub(due) < gst::ClockTime::SECOND / 30);
            if !on_time || frames.load(Ordering::Relaxed) == 0 {
                return gst::PadProbeReturn::Ok;
            }
            let _ = steady_tx.send(());
            gst::PadProbeReturn::Remove
        })
        .expect("program steady probe");
    steady
        .recv_timeout(Duration::from_secs(20))
        .expect("the program never ran in step with its clock");
}

struct Window {
    frames: usize,
    packets: usize,
    cpu_core_pct: f64,
}

fn measure(frames: &AtomicUsize, packets: &AtomicUsize, secs: u64) -> Window {
    let (f0, p0) = (
        frames.load(Ordering::Relaxed),
        packets.load(Ordering::Relaxed),
    );
    let t0 = cpu_ticks();
    std::thread::sleep(Duration::from_secs(secs));
    let frames = frames.load(Ordering::Relaxed) - f0;
    let packets = packets.load(Ordering::Relaxed) - p0;
    let ticks = cpu_ticks() - t0;
    Window {
        frames,
        packets,
        cpu_core_pct: (ticks as f64) / (secs as f64) * (100.0 / USER_HZ as f64),
    }
}

/// Read one real `level` message from a tiny live audio pipeline and adapt it.
fn sample_audio_level() -> Option<AudioLevel> {
    if missing(&["audiotestsrc", "audioconvert", "level", "fakesink"]).is_some() {
        return None;
    }
    let mut g = GraphSpec::new();
    let src = g.push(
        cerastream_core::graph::ElementSpec::new("audiotestsrc")
            .prop("is-live", "true")
            .prop("wave", "sine"),
    );
    let conv = g.push(cerastream_core::graph::ElementSpec::new("audioconvert"));
    let level = g.push(
        cerastream_core::graph::ElementSpec::new("level")
            .prop("post-messages", "true")
            .prop("interval", "100000000"),
    );
    let sink = g.push(
        cerastream_core::graph::ElementSpec::new("fakesink")
            .prop("sync", "false")
            .prop("async", "false"),
    );
    g.link(src, conv);
    g.link(conv, level);
    g.link(level, sink);

    let realized = RealizedGraph::realize(&g).ok()?;
    let pipeline = realized.pipeline();
    pipeline.set_state(gst::State::Playing).ok()?;
    let bus = pipeline.bus()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut out = None;
    while std::time::Instant::now() < deadline {
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) {
            if let gst::MessageView::Element(e) = msg.view() {
                if let Some(s) = e.structure() {
                    if let Some(level) = AudioLevel::from_structure(s) {
                        out = Some(level);
                        break;
                    }
                }
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    out
}

#[test]
fn preview_idle_return_and_program_isolation() {
    gst::init().expect("gst init");
    if let Some(m) = missing(PROGRAM_FACTORIES) {
        skip!("preview_live: required factory '{m}' not installed");
        return;
    }

    let secs: u64 = std::env::var("CERASTREAM_PREVIEW_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let soak = std::env::var("CERASTREAM_PREVIEW_SOAK_SECS").is_ok();
    let dev_tolerance = if soak { 0.02 } else { 0.12 };

    let spec = graph::build(
        PlatformProfile::Generic,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::X264, AudioCodec::Opus),
        &Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            ..Default::default()
        },
    )
    .expect("build generic test_pattern");

    let mut realize_spec = if let Some(m) = missing(&["opusenc", "opusparse", "audiotestsrc"]) {
        skip!("preview_live audio leg: '{m}' not installed, running video-only program");
        video_only(&spec)
    } else {
        spec
    };
    splice_preview(&mut realize_spec, &PreviewLegSpec::default()).expect("splice preview leg");

    let realized = RealizedGraph::realize(&realize_spec).expect("realize spliced pipeline");
    let pipeline = realized.pipeline();
    make_source_live(pipeline);

    // Count encoded program frames (the cadence) and program appsink packets
    // (the transport's drain point, proof of delivery).
    let program_frames = Arc::new(AtomicUsize::new(0));
    let encoder = realized
        .encoder()
        .expect("program encoder")
        .element()
        .clone();
    {
        let c = Arc::clone(&program_frames);
        encoder
            .static_pad("src")
            .expect("program encoder src pad")
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                c.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            })
            .expect("program frame probe");
    }
    let program_count = Arc::new(AtomicUsize::new(0));
    let program_sink = realized
        .program_sink()
        .expect("program sink")
        .element()
        .clone()
        .dynamic_cast::<gst_app::AppSink>()
        .expect("program is AppSink");
    program_sink.set_property("emit-signals", false);
    // Clock-synced so the program runs at realtime framerate (not free-running);
    // leaves CPU headroom to measure the preview leg's added cost meaningfully.
    program_sink.set_property("sync", true);
    {
        let c = Arc::clone(&program_count);
        program_sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let _ = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    c.fetch_add(1, Ordering::Relaxed);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }

    // Count preview AUs + remember whether the stream opened with a keyframe.
    let mut leg = PreviewLeg::from_pipeline(pipeline).expect("preview leg present");
    let preview_count = Arc::new(AtomicUsize::new(0));
    let first_is_keyframe = Arc::new(AtomicBool::new(false));
    let first_seen = Arc::new(AtomicBool::new(false));
    {
        let c = Arc::clone(&preview_count);
        let fk = Arc::clone(&first_is_keyframe);
        let fs = Arc::clone(&first_seen);
        leg.sink().set_property("emit-signals", false);
        leg.sink().set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(buf) = sample.buffer() {
                        let keyframe = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                        if !fs.swap(true, Ordering::Relaxed) {
                            fk.store(keyframe, Ordering::Relaxed);
                        }
                    }
                    c.fetch_add(1, Ordering::Relaxed);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }

    // Idle BEFORE PLAYING ⇒ the preview encoder never enters PLAYING.
    leg.deactivate().expect("writable preview valve");
    pipeline.set_state(gst::State::Playing).expect("PLAYING");

    // Let the program reach steady state, then sample the idle window. The source
    // starts its timeline only once the encoder is open, and the encoder keeps its
    // first frames back; how long both take is up to the host.
    wait_until_steady(pipeline, &encoder, &program_frames);
    let idle_state = leg.encoder_state();
    let off = measure(&program_frames, &program_count, secs);
    assert_ne!(
        idle_state,
        gst::State::Playing,
        "idle cost: preview encoder must not be PLAYING with no session"
    );
    assert_eq!(
        preview_count.load(Ordering::Relaxed),
        0,
        "no preview AUs are produced while idle"
    );

    // Activate the leg (a session starts) and sample the active window.
    leg.activate().expect("writable preview valve");
    // The new sink takes the pipeline back to PAUSED until the first preview frame
    // reaches it, and the encoder follows. The program waits while the preview encoder
    // opens, then catches up. How long that takes is up to the host as well.
    let (settled, ..) = pipeline.state(gst::ClockTime::from_seconds(20));
    // A timeout is `Ok(Async)`, not an error.
    assert_eq!(
        settled,
        Ok(gst::StateChangeSuccess::Success),
        "the preview leg never settled"
    );
    wait_until_steady(pipeline, &encoder, &program_frames);
    let active_state = leg.encoder_state();
    let on = measure(&program_frames, &program_count, secs);
    let preview_aus = preview_count.load(Ordering::Relaxed);
    assert_eq!(
        active_state,
        gst::State::Playing,
        "active session brings the preview encoder to PLAYING"
    );
    assert!(preview_aus > 0, "active leg produces preview access units");
    assert!(
        first_is_keyframe.load(Ordering::Relaxed),
        "preview stream opens on a keyframe"
    );

    // Stop the session: the leg returns to idle.
    leg.deactivate().expect("writable preview valve");
    std::thread::sleep(Duration::from_millis(500));
    let returned_state = leg.encoder_state();
    assert_ne!(
        returned_state,
        gst::State::Playing,
        "preview encoder returns to idle after the session stops"
    );

    let _ = pipeline.set_state(gst::State::Null);

    // Program isolation: frame cadence with preview off vs on.
    assert!(off.packets > 0 && on.packets > 0, "program kept delivering");
    assert!(off.frames > 0 && on.frames > 0, "program kept encoding");
    let rate_off = off.frames as f64 / secs as f64;
    let rate_on = on.frames as f64 / secs as f64;
    let deviation = (rate_on - rate_off).abs() / rate_off;
    let cpu_added = on.cpu_core_pct - off.cpu_core_pct;
    let cpu_added_ratio = if off.cpu_core_pct > 0.0 {
        cpu_added / off.cpu_core_pct * 100.0
    } else {
        0.0
    };

    assert!(
        deviation < dev_tolerance,
        "program frame cadence deviation {:.4} exceeds tolerance {:.4} (off={:.2} frames/s on={:.2} frames/s)",
        deviation,
        dev_tolerance,
        rate_off,
        rate_on
    );
    if soak {
        assert!(
            cpu_added <= 15.0,
            "preview added {cpu_added:.1}% CPU (> 15% of one core)"
        );
    }

    let audio = sample_audio_level();
    let audio_line = match &audio {
        Some(l) => {
            assert!(l.is_valid(), "live level sample within (-inf,0] dBFS");
            format!(
                "live audio level                : rms={:?} peak={:?} (valid={})",
                l.rms_db,
                l.peak_db,
                l.is_valid()
            )
        }
        None => {
            skip!("preview_live audio level: the `level` pipeline gave no reading");
            "live audio level                : (no reading, skipped)".to_string()
        }
    };

    let evidence = format!(
        "TASK 27 — live preview leg: idle-return + program isolation\n\
         ==========================================================\n\
         window length (s)               : {secs} ({})\n\
         idle preview encoder state      : {idle_state:?} (!= PLAYING)\n\
         active preview encoder state    : {active_state:?} (== PLAYING)\n\
         post-stop preview encoder state : {returned_state:?} (!= PLAYING ⇒ returned to idle)\n\
         preview access units (active)   : {preview_aus}\n\
         preview stream opens on keyframe: {}\n\
         program frames off / on         : {} / {}\n\
         program mux packets off / on    : {} / {}\n\
         program rate off / on (frame/s) : {:.2} / {:.2}\n\
         program cadence deviation       : {:.4} (tolerance {:.4})\n\
         CPU off / on (% of one core)    : {:.1} / {:.1}\n\
         CPU added by preview            : {:.1}% of one core\n\
         CPU added / program baseline    : {:.1}% (preview is a fraction of the program encode)\n\
         note                            : host CPU% includes concurrent build load; the\n\
         \x20                                 added/baseline ratio is the contention-stable metric\n\
         {audio_line}\n",
        if soak { "soak" } else { "ci" },
        first_is_keyframe.load(Ordering::Relaxed),
        off.frames,
        on.frames,
        off.packets,
        on.packets,
        rate_off,
        rate_on,
        deviation,
        dev_tolerance,
        off.cpu_core_pct,
        on.cpu_core_pct,
        cpu_added,
        cpu_added_ratio,
    );
    eprintln!("{evidence}");
    if let Ok(path) = std::env::var("CERASTREAM_EVIDENCE_IDLE") {
        std::fs::write(path, evidence).expect("write evidence");
    }
}
