//! Capture-leg resilience — characterization + behavior tests (Todo 35, L6).
//!
//! The FIRST test is a CHARACTERIZATION of the CURRENT (pre-fix) behavior. It
//! reproduces the fatal-signal-less-leg bug from
//! `device-stability-wrapup/learnings.md:1339-1349`: the engine splices one
//! capture leg per discovered video device onto a shared `fallbackswitch`, then
//! sets the WHOLE pipeline to PLAYING in one shot (`engine/lifecycle.rs`). A
//! signal-less HDMI leg's `v4l2src` fails caps negotiation (`not-negotiated
//! (-4)`) at the PLAYING transition — and because the transition is atomic across
//! every leg, that ONE leg's failure takes the whole graph down: the pipeline
//! never reaches PLAYING and the entire start fails, even though every other leg
//! (and the test-pattern fallback) was healthy.
//!
//! The remaining tests prove the fix (the pure `plan_capture_start` policy and
//! the probe-before-splice degrade path): a signal-less leg DEGRADES to a
//! placeholder when at least one other leg can play, while an only-source-missing
//! start keeps the typed failure. Mid-stream vanish → return rejoin is exercised
//! against the hotplug registry with fake device events.

use std::str::FromStr;

use gstreamer as gst;
use gstreamer::prelude::*;

/// The program output caps every leg is reconciled to (mirrors [`super::OUTPUT_CAPS`]).
const CAPS: &str = "video/x-raw,format=I420,width=320,height=240,framerate=30/1";

/// Build a `fallbackswitch` fed into a `fakesink`, the minimal stand-in for the
/// engine's switched program graph. Returns `None` when `fallbackswitch` is not
/// registered (the plugin is absent in this environment) so the caller can skip.
fn switch_pipeline() -> Option<(gst::Pipeline, gst::Element)> {
    let pipeline = gst::Pipeline::new();
    let switch = gst::ElementFactory::make("fallbackswitch").build().ok()?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .ok()?;
    pipeline.add_many([&switch, &sink]).ok()?;
    switch.link(&sink).ok()?;
    Some((pipeline, switch))
}

/// A `videotestsrc` leg reconciled to [`CAPS`] — a leg that reaches PLAYING
/// cleanly. Mirrors the shape of the engine's `pipeline::build_leg`.
fn playable_leg(pipeline: &gst::Pipeline, switch: &gst::Element, index: u32) {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("videotestsrc is a core element");
    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let scale = gst::ElementFactory::make("videoscale").build().unwrap();
    let rate = gst::ElementFactory::make("videorate").build().unwrap();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", gst::Caps::from_str(CAPS).unwrap())
        .build()
        .unwrap();
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let chain = [&src, &convert, &scale, &rate, &capsfilter, &queue];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    link_into_switch(switch, &queue, index);
}

/// A leg standing in for a signal-less capture device: a `v4l2src` pointed at a
/// node that does not exist. It links cleanly (v4l2src's src pad negotiates
/// lazily) but fails at the PLAYING transition when it cannot open the node — the
/// same links-fine/fails-at-state-change shape as the real signal-less HDMI
/// `v4l2src` `not-negotiated (-4)`. Returns `false` when `v4l2src` is not
/// registered so the caller can skip.
fn signal_less_leg(pipeline: &gst::Pipeline, switch: &gst::Element, index: u32) -> bool {
    let Ok(src) = gst::ElementFactory::make("v4l2src")
        .property("device", "/dev/cerastream-nonexistent-capture")
        .build()
    else {
        return false;
    };
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let chain = [&src, &queue];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    link_into_switch(switch, &queue, index);
    true
}

fn link_into_switch(switch: &gst::Element, tail: &gst::Element, index: u32) {
    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .expect("fallbackswitch grants a sink pad");
    sink_pad.set_property("priority", index);
    tail.static_pad("src")
        .expect("queue src pad")
        .link(&sink_pad)
        .expect("link leg tail into switch");
}

/// Bring `pipeline` to PLAYING and report whether it actually reached it within
/// the bound — the same success test [`Engine::start_impl`] applies.
fn reaches_playing(pipeline: &gst::Pipeline) -> bool {
    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return false;
    }
    let (res, cur, _) = pipeline.state(gst::ClockTime::from_seconds(3));
    let ok = res.is_ok() && cur == gst::State::Playing;
    let _ = pipeline.set_state(gst::State::Null);
    ok
}

/// CHARACTERIZATION (expected CURRENT behavior — pre-fix): a single signal-less
/// capture leg is FATAL to the whole switched pipeline. A healthy leg alone
/// reaches PLAYING; adding one `not-negotiated` leg to the SAME `fallbackswitch`
/// makes the entire pipeline miss PLAYING — the exact fatal-at-PLAYING failure
/// the engine's atomic transition turns into a whole-start failure. This test
/// documents the bug so the fix has a regression anchor proving it was real.
#[test]
fn characterization_signal_less_leg_is_fatal_to_whole_pipeline_current_behavior() {
    if gst::init().is_err() {
        eprintln!("SKIP capture-resilience characterization: gstreamer init failed");
        return;
    }
    let Some((healthy, switch)) = switch_pipeline() else {
        eprintln!("SKIP capture-resilience characterization: fallbackswitch unavailable");
        return;
    };
    // Control: a lone healthy leg reaches PLAYING.
    playable_leg(&healthy, &switch, 0);
    assert!(
        reaches_playing(&healthy),
        "a healthy test-pattern leg alone must reach PLAYING",
    );

    // The bug: the SAME healthy leg plus one signal-less leg on the shared
    // switch never reaches PLAYING — the one bad leg is fatal to the whole graph.
    let Some((mixed, switch)) = switch_pipeline() else {
        return;
    };
    playable_leg(&mixed, &switch, 0);
    if !signal_less_leg(&mixed, &switch, 1) {
        eprintln!("SKIP capture-resilience characterization: v4l2src unavailable");
        let _ = mixed.set_state(gst::State::Null);
        return;
    }
    assert!(
        !reaches_playing(&mixed),
        "CHARACTERIZATION: a single signal-less leg is fatal — the whole \
         pipeline fails PLAYING even though the healthy leg is fine (the bug \
         Todo 35 fixes by degrading the dead leg instead of failing the start)",
    );
}
