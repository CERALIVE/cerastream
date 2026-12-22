//! Live-graph integration test (the `gst` feature): build the generic
//! `test_pattern` graph programmatically, realize it into a `gst::Pipeline`, run
//! it for 5 s of output, and assert the program appsink delivers buffers while the typed
//! encoder handle drives the live `bitrate` property — the exact touchpoints the
//! transport and the bitrate controller use.
//!
//! Audio uses Opus so the graph realizes on hosts without an AAC encoder (the AAC
//! encoders are not part of a base GStreamer install). If a required factory is
//! genuinely missing the test skips rather than fails — CI without `x264enc`
//! should not break, but a normal install runs it for real.

#![cfg(feature = "gst")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::graph::{
    self, AudioCodec, ElementSpec, EncodeSpec, Framerate, GraphSpec, Link, Overrides,
    PlatformProfile, RealizedGraph, Resolution, Role, SourceKind, VideoCodec,
};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const VIDEO_REQUIRED: &[&str] = &[
    "videotestsrc",
    "capsfilter",
    "queue",
    "textoverlay",
    "videoconvert",
    "x264enc",
    "h264parse",
    "mpegtsmux",
    "appsink",
];

const AUDIO_REQUIRED: &[&str] = &["audiotestsrc", "opusenc", "opusparse"];

fn all_present(factories: &[&str]) -> bool {
    factories
        .iter()
        .all(|f| gst::ElementFactory::find(f).is_some())
}

fn missing(factories: &[&str]) -> Option<String> {
    factories
        .iter()
        .find(|f| gst::ElementFactory::find(f).is_none())
        .map(|f| (*f).to_string())
}

/// Drop the audio leg from a built spec, keeping the video chain + mux + sink.
/// Used when the host has no realizable audio encoder/parser pair, so the live
/// program is a video-only MPEG-TS that still exercises the program appsink.
fn video_only(spec: &GraphSpec) -> GraphSpec {
    let audio: Vec<usize> = collect_audio_indices(spec);
    let drop: std::collections::BTreeSet<usize> = audio.into_iter().collect();

    let mut remap = vec![usize::MAX; spec.elements.len()];
    let mut out = GraphSpec::new();
    for (i, e) in spec.elements.iter().enumerate() {
        if drop.contains(&i) {
            continue;
        }
        remap[i] = out.push(ElementSpec {
            factory: e.factory.clone(),
            name: e.name.clone(),
            role: e.role,
            props: e.props.clone(),
        });
    }
    for l in &spec.links {
        if drop.contains(&l.from) || drop.contains(&l.to) {
            continue;
        }
        out.links.push(Link {
            from: remap[l.from],
            from_pad: l.from_pad.clone(),
            to: remap[l.to],
            to_pad: l.to_pad.clone(),
        });
    }
    out
}

/// All elements on the audio leg: everything reachable forward from the audio
/// source up to (but excluding) the mux.
fn collect_audio_indices(spec: &GraphSpec) -> Vec<usize> {
    let Some(mux) = spec.role_index(Role::Mux) else {
        return Vec::new();
    };
    let Some(start) = spec.role_index(Role::AudioSource) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut stack = vec![start];
    while let Some(n) = stack.pop() {
        if n == mux || !seen.insert(n) {
            continue;
        }
        for l in &spec.links {
            if l.from == n && l.to != mux {
                stack.push(l.to);
            }
        }
    }
    seen.into_iter().collect()
}

#[test]
fn live_test_pattern_graph_streams_and_bitrate_is_settable() {
    gst::init().expect("gst init");
    if let Some(missing) = missing(VIDEO_REQUIRED) {
        eprintln!("SKIP live_graph: required video element '{missing}' not installed");
        return;
    }

    // The generic test_pattern program: videotestsrc → … → x264enc(venc_kbps) →
    // … → mpegtsmux → appsink, plus an Opus audio leg.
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
    .expect("build generic test_pattern spec");

    // Realize the full A/V graph when the host has an audio encoder/parser pair;
    // otherwise drop to a video-only program (still exercises the program sink).
    let audio_ok = all_present(AUDIO_REQUIRED);
    let realize_spec = if audio_ok {
        spec.clone()
    } else {
        video_only(&spec)
    };
    if !audio_ok {
        eprintln!("live_graph: audio leg not realizable here, running video-only program");
    }

    // The spec is realized element-by-element — never gst_parse_launch.
    let realized = RealizedGraph::realize(&realize_spec).expect("realize pipeline");

    // Count buffers at the program appsink.
    let count = Arc::new(AtomicUsize::new(0));
    let sink = realized
        .program_sink()
        .expect("program sink handle")
        .element()
        .clone()
        .dynamic_cast::<gst_app::AppSink>()
        .expect("appsink is an AppSink");
    sink.set_property("emit-signals", false);
    sink.set_property("sync", false);
    {
        let count = Arc::clone(&count);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    count.fetch_add(1, Ordering::Relaxed);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }

    // The typed encoder handle is the bitrate controller's only touchpoint.
    let encoder = realized.encoder().expect("encoder handle");
    encoder.set_bitrate(3500).expect("writable bitrate");
    assert_eq!(
        encoder.bitrate(),
        3500,
        "bitrate set via the typed encoder handle reads back"
    );
    assert!(realized.overlay().is_some(), "overlay role handle present");
    assert!(
        realized.video_delay().is_none(),
        "test pattern has no v_delay"
    );
    assert_eq!(
        spec.role_index(Role::ProgramSink),
        spec.elements.iter().position(|e| e.factory == "appsink"),
        "program sink role resolves to the appsink"
    );

    let pipeline = realized.pipeline();
    pipeline
        .set_state(gst::State::Playing)
        .expect("set PLAYING");

    // Run ~5 s from the first buffer, draining the bus so errors surface. The encoder
    // opens before that buffer, and how long it takes is up to the host.
    let bus = pipeline.bus().expect("bus");
    let mut deadline = Instant::now() + Duration::from_secs(20);
    let mut flowing = false;
    let mut bus_error = None;
    while Instant::now() < deadline {
        if !flowing && count.load(Ordering::Relaxed) > 0 {
            flowing = true;
            deadline = Instant::now() + Duration::from_secs(5);
        }
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
            match msg.view() {
                gst::MessageView::Error(e) => {
                    bus_error = Some(format!("{} ({:?})", e.error(), e.debug()));
                    break;
                }
                gst::MessageView::Eos(_) => break,
                _ => {}
            }
        }
    }

    // Change bitrate live mid-run to prove it is settable on a PLAYING graph.
    encoder.set_bitrate(5000).expect("writable bitrate");
    assert_eq!(encoder.bitrate(), 5000);

    pipeline
        .set_state(gst::State::Null)
        .expect("set NULL clean");

    assert!(bus_error.is_none(), "pipeline error: {bus_error:?}");
    let n = count.load(Ordering::Relaxed);
    assert!(
        n >= 100,
        "expected >=100 buffers at the program appsink, got {n}"
    );
    eprintln!("live_graph: {n} buffers at program appsink; bitrate set/read OK; NULL clean");
}
