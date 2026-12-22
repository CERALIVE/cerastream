//! Pad-aware realize contract (`gst` feature): three properties Todo 40 locks
//! for Todo 8's real-capture graphs.
//!
//! 1. Named-pad links are realized with `Element::link_pads` — the resulting
//!    pipeline's static pads (source src, sink sink) actually carry the peer
//!    the spec named.
//! 2. Deferred links from a dynamic source (`flvdemux`) complete on the
//!    `pad-added` signal — a headless `audiotestsrc → raw PCM caps → flvmux →
//!    flvdemux → queue → appsink` fixture reaches PLAYING, buffers arrive at the
//!    sink, and the demux src pad is peered to the specified downstream chain.
//! 3. Teardown drops every `pad-added` handler — the sentinel `Arc<()>` a
//!    binding carries goes to strong-count zero after `RealizedGraph::drop`,
//!    a `Weak::upgrade` check locks it. No leak, no ghost signal callbacks.

#![cfg(feature = "gst")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use cerastream_core::graph::{ElementSpec, GraphSpec, RealizedGraph, Role};
use cerastream_testkit::skip;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const DYNAMIC_PAD_REQUIRED: &[&str] = &[
    "audiotestsrc",
    "capsfilter",
    "flvmux",
    "flvdemux",
    "queue",
    "appsink",
];

fn missing(factories: &[&str]) -> Option<String> {
    factories
        .iter()
        .find(|f| gst::ElementFactory::find(f).is_none())
        .map(|f| (*f).to_string())
}

/// A three-element chain `identity name=a` → `identity name=b` linked with
/// explicit `src`/`sink` pad names — the simplest possible spec exercising the
/// `Element::link_pads` branch in [`RealizedGraph::realize`]. Both pads are
/// static and present at construction, so realize completes synchronously.
#[test]
fn named_pad_link_realizes_with_pads_actually_connected() {
    gst::init().expect("gst init");

    let mut spec = GraphSpec::new();
    let a = spec.push(ElementSpec::new("identity").named("a", Role::VideoSource));
    let b = spec.push(ElementSpec::new("identity").named("b", Role::VideoDelay));
    spec.link_pad(a, Some("src"), b, Some("sink"));

    let realized = RealizedGraph::realize(&spec).expect("realize named-pad spec");
    let pipeline = realized.pipeline();
    let a_element = pipeline.by_name("a").expect("element 'a' in pipeline");
    let b_element = pipeline.by_name("b").expect("element 'b' in pipeline");

    let a_src = a_element
        .static_pad("src")
        .expect("identity `a` exposes a static src pad");
    let b_sink = b_element
        .static_pad("sink")
        .expect("identity `b` exposes a static sink pad");
    assert!(
        a_src.is_linked(),
        "a.src must be linked after pad-aware realize"
    );
    assert!(
        b_sink.is_linked(),
        "b.sink must be linked after pad-aware realize"
    );
    let peer = a_src.peer().expect("a.src has a peer after link");
    assert_eq!(
        peer.name(),
        b_sink.name(),
        "a.src peer must be b.sink, not some other pad"
    );
}

/// Raw PCM in FLV exercises deferred pad linking without any codec. Do not
/// replace this with H.264/decodebin: host autoplug ranks can select a hardware
/// decoder with no usable GPU, testing decoder availability instead of linking.
#[test]
fn flvdemux_deferred_link_completes_on_pad_added() {
    gst::init().expect("gst init");
    assert_eq!(
        missing(DYNAMIC_PAD_REQUIRED),
        None,
        "dynamic-pad fixture requires base/good GStreamer plugins"
    );

    let mut spec = GraphSpec::new();
    let src = spec.push(
        ElementSpec::new("audiotestsrc")
            .prop("num-buffers", "30")
            .prop("is-live", "false")
            .with_role(Role::AudioSource),
    );
    let src_caps = spec.push(ElementSpec::caps(
        "audio/x-raw,format=S16LE,layout=interleaved,rate=44100,channels=1",
    ));
    let mux = spec.push(ElementSpec::new("flvmux").prop("streamable", "true"));
    let demux = spec.push(ElementSpec::new("flvdemux").named("demux", Role::Demux));
    let queue = spec.push(ElementSpec {
        name: Some("queue".to_string()),
        ..ElementSpec::new("queue")
    });
    let sink = spec.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));

    spec.link(src, src_caps);
    spec.link_pad(src_caps, None, mux, Some("audio"));
    spec.link(mux, demux);
    spec.link(demux, queue);
    spec.link(queue, sink);

    let realized = RealizedGraph::realize(&spec).expect("realize raw PCM demux spec");
    let pipeline = realized.pipeline();
    let demux_element = pipeline.by_name("demux").expect("flvdemux in pipeline");
    assert!(
        demux_element.src_pads().is_empty(),
        "the source pad must not exist at realize time"
    );

    let sink_element = pipeline.by_name("appsink").expect("appsink in pipeline");
    let appsink: &gst_app::AppSink = sink_element
        .dynamic_cast_ref::<gst_app::AppSink>()
        .expect("appsink is a GstAppSink");
    appsink.set_property("sync", false);
    appsink.set_property("emit-signals", true);

    let received = Arc::new(AtomicUsize::new(0));
    let received_for_cb = received.clone();
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                if s.pull_sample().is_ok() {
                    received_for_cb.fetch_add(1, Ordering::SeqCst);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline PLAYING");

    let deadline = Instant::now() + Duration::from_secs(15);
    while received.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let count = received.load(Ordering::SeqCst);
    assert!(
        count > 0,
        "flvdemux's deferred link must complete on pad-added — the appsink \
         received {count} buffers within the wait window (expected > 0)"
    );

    let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(1));
    result.expect("PLAYING transition completes");
    assert_eq!(state, gst::State::Playing);
    let demux_src = demux_element
        .static_pad("audio")
        .expect("dynamic audio pad appeared");
    let queue_element = pipeline.by_name("queue").expect("queue in pipeline");
    assert_eq!(
        demux_src.peer(),
        queue_element.static_pad("sink"),
        "the dynamic pad must connect to the exact queue sink named by the spec"
    );
    assert_eq!(
        queue_element.static_pad("src").expect("queue src").peer(),
        appsink.static_pad("sink"),
        "the downstream chain must terminate at the appsink"
    );

    pipeline.set_state(gst::State::Null).expect("pipeline NULL");
}

/// A minimal `flvdemux` spec — no data flow needed — that proves the
/// `pad-added` handler is disconnected (and its closure captures released)
/// when `RealizedGraph` is dropped. The binding carries a phantom `Arc<()>`
/// whose clone lives inside the closure; downgrading before drop and
/// upgrading after MUST see `None`.
#[test]
fn pad_added_handlers_are_dropped_when_realized_graph_is_dropped() {
    gst::init().expect("gst init");
    if gst::ElementFactory::find("flvdemux").is_none() {
        skip!("pad_aware_realize teardown: `flvdemux` (gst-plugins-good) not installed");
        return;
    }

    let mut spec = GraphSpec::new();
    let src = spec.push(ElementSpec::new("fakesrc"));
    let demux = spec.push(ElementSpec::new("flvdemux").named("demux", Role::Demux));
    let video_delay = spec.push(ElementSpec::new("identity").named("v_delay", Role::VideoDelay));
    let audio_delay = spec.push(ElementSpec::new("identity").named("a_delay", Role::AudioDelay));
    spec.link(src, demux);
    spec.link_pad(demux, Some("video"), video_delay, None);
    spec.link_pad(demux, Some("audio"), audio_delay, None);

    let realized = RealizedGraph::realize(&spec).expect("realize flvdemux spec");

    // Reach into the (test-only) accessor to weak-ref the sentinel marker the
    // pad-added binding holds. Two strong refs exist while the graph is alive:
    // one in the binding, one inside the pad-added closure.
    let weak: Weak<()> = realized
        .pad_added_marker_weak_for_test("demux")
        .expect("demux binding must exist");
    assert!(
        weak.upgrade().is_some(),
        "sentinel must be alive while RealizedGraph holds the binding"
    );

    drop(realized);
    assert!(
        weak.upgrade().is_none(),
        "pad-added handler leaked — sentinel still strong after RealizedGraph drop \
         (closure was not released; signal is still connected)"
    );
}
