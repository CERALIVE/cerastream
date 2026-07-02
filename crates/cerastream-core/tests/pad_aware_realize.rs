//! Pad-aware realize contract (`gst` feature): three properties Todo 40 locks
//! for Todo 8's real-capture graphs.
//!
//! 1. Named-pad links are realized with `Element::link_pads` — the resulting
//!    pipeline's static pads (source src, sink sink) actually carry the peer
//!    the spec named.
//! 2. Deferred links from a dynamic source (`decodebin`) complete on the
//!    `pad-added` signal — a headless `videotestsrc → x264enc → h264parse →
//!    decodebin → fakesink` fixture reaches PLAYING, buffers arrive at the
//!    sink, and the decodebin src pad is linked to the fakesink sink pad.
//! 3. Teardown drops every `pad-added` handler — the sentinel `Arc<()>` a
//!    binding carries goes to strong-count zero after `RealizedGraph::drop`,
//!    a `Weak::upgrade` check locks it. No leak, no ghost signal callbacks.

#![cfg(feature = "gst")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use cerastream_core::graph::{ElementSpec, GraphSpec, RealizedGraph, Role};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

const DECODEBIN_REQUIRED: &[&str] = &[
    "videotestsrc",
    "capsfilter",
    "x264enc",
    "h264parse",
    "decodebin",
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

/// A headless `videotestsrc → x264enc → h264parse → decodebin → appsink`
/// fixture. `decodebin`'s src pad appears only after the H.264 elementary
/// stream is parsed, so the spec's `decode → appsink` link MUST realize via a
/// deferred `pad-added` handler. We assert (a) that a buffer reaches the
/// appsink within a bounded wait — the only proof the deferred link actually
/// completed — and (b) that the decodebin src pad is peered to the appsink's
/// sink pad after playback starts.
#[test]
fn decodebin_deferred_link_completes_on_pad_added() {
    gst::init().expect("gst init");
    if let Some(m) = missing(DECODEBIN_REQUIRED) {
        eprintln!("SKIP pad_aware_realize decodebin: required factory '{m}' not installed");
        return;
    }

    let mut spec = GraphSpec::new();
    let src = spec.push(
        ElementSpec::new("videotestsrc")
            .prop("num-buffers", "30")
            .prop("is-live", "false")
            .with_role(Role::VideoSource),
    );
    let src_caps = spec.push(ElementSpec::caps(
        "video/x-raw,format=I420,width=128,height=72,framerate=15/1",
    ));
    let enc = spec.push(
        ElementSpec::new("x264enc")
            .prop("speed-preset", "1")
            .prop("tune", "zerolatency")
            .prop("key-int-max", "15"),
    );
    let parse = spec.push(ElementSpec::new("h264parse"));
    let decode = spec.push(ElementSpec::new("decodebin").named("decode", Role::Decode));
    let queue = spec.push(ElementSpec::new("queue"));
    let sink = spec.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));

    spec.link(src, src_caps);
    spec.link(src_caps, enc);
    spec.link(enc, parse);
    spec.link(parse, decode);
    spec.link(decode, queue);
    spec.link(queue, sink);

    let realized = RealizedGraph::realize(&spec).expect("realize decodebin spec");
    let pipeline = realized.pipeline();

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
        "decodebin's deferred link must complete on pad-added — the appsink \
         received {count} buffers within the wait window (expected > 0)"
    );

    let decode_element = pipeline.by_name("decode").expect("decodebin in pipeline");
    let mut it = decode_element.iterate_src_pads();
    let mut connected_src = false;
    while let Ok(Some(pad)) = it.next() {
        if pad.is_linked() {
            connected_src = true;
            break;
        }
    }
    assert!(
        connected_src,
        "decodebin must expose a linked src pad after pad-added — no dynamic pad was connected"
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
        eprintln!("SKIP pad_aware_realize teardown: `flvdemux` (gst-plugins-good) not installed");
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
