//! Live end-to-end proof that the standalone idle-preview pipeline (Todo 58)
//! actually produces real H.264 access units — the guarantee that "preview works
//! while the engine is idle" is genuine, not a plumbing stub.
//!
//! Builds the idle-preview spec via [`build_idle_preview_spec`] from a
//! `videotestsrc` source (the audio branch a test pattern carries — which a real
//! capture device does not — is pruned so we realize exactly the video encode
//! chain the product path builds for a raw device), realizes it through the SAME
//! `RealizedGraph` the program pipeline uses, brings it to PLAYING, and asserts a
//! keyframe-bearing H.264 sample lands on the appsink within a bounded deadline.

#![cfg(feature = "gst")]

use std::time::{Duration, Instant};

use cerastream_core::graph::spec::{ElementSpec, GraphSpec, Link};
use cerastream_core::graph::{Framerate, Resolution};
use cerastream_core::preview::{
    build_idle_preview_spec, IdlePreviewPipeline, IdlePreviewSpec, PlayOutcome,
};
use cerastream_core::sources::{InputKind, SourceSpec};

use gstreamer as gst;
use gstreamer::prelude::*;

/// Keep only the elements reachable (backward) from the terminal appsink, then
/// re-index the graph. A `videotestsrc` `SourceSpec` also carries a muted audio
/// tone leg (`audiotestsrc → audioconvert → capsfilter`) that a real capture
/// device never has and the idle preview does not consume; pruning it lets us
/// realize the exact video chain hermetically.
fn prune_to_appsink(spec: &GraphSpec) -> GraphSpec {
    let sink = spec
        .elements
        .iter()
        .position(|e| e.factory == "appsink")
        .expect("idle spec has an appsink");

    // Backward reachability from the appsink over the link graph.
    let mut keep = vec![false; spec.elements.len()];
    let mut stack = vec![sink];
    keep[sink] = true;
    while let Some(node) = stack.pop() {
        for l in &spec.links {
            if l.to == node && !keep[l.from] {
                keep[l.from] = true;
                stack.push(l.from);
            }
        }
    }

    // Re-index kept elements densely.
    let mut remap = vec![usize::MAX; spec.elements.len()];
    let mut pruned = GraphSpec::new();
    for (i, e) in spec.elements.iter().enumerate() {
        if keep[i] {
            remap[i] = pruned.push(clone_element(e));
        }
    }
    for l in &spec.links {
        if keep[l.from] && keep[l.to] {
            pruned.links.push(Link {
                from: remap[l.from],
                from_pad: l.from_pad.clone(),
                to: remap[l.to],
                to_pad: l.to_pad.clone(),
            });
        }
    }
    pruned
}

fn clone_element(e: &ElementSpec) -> ElementSpec {
    let mut out = ElementSpec::new(&e.factory);
    out.name = e.name.clone();
    out.role = e.role;
    out.props = e.props.clone();
    out
}

#[test]
fn idle_preview_emits_real_h264_access_units_while_idle() {
    if gst::init().is_err() {
        eprintln!("SKIP idle_preview_live: gstreamer init failed");
        return;
    }
    for factory in ["videotestsrc", "x264enc", "h264parse", "appsink"] {
        if gst::ElementFactory::find(factory).is_none() {
            eprintln!("SKIP idle_preview_live: missing element {factory}");
            return;
        }
    }

    let source = SourceSpec::build(InputKind::TestPattern {
        resolution: Resolution::P1080,
        framerate: Framerate::F30,
    });
    let spec = build_idle_preview_spec(&source, None, &IdlePreviewSpec::default());
    let spec = prune_to_appsink(&spec);

    let pipeline = IdlePreviewPipeline::realize(&spec).expect("realize idle preview pipeline");
    let sink = pipeline
        .sink()
        .expect("idle preview pipeline exposes its appsink");
    pipeline
        .play()
        .expect("idle preview pipeline reaches PLAYING");

    // Pull encoded samples until we observe a keyframe-bearing H.264 buffer, or
    // the deadline elapses. A generous deadline covers software x264 preroll.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_h264 = false;
    let mut got_keyframe = false;
    while Instant::now() < deadline {
        match sink.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
            Some(sample) => {
                if let Some(caps) = sample.caps() {
                    if let Some(s) = caps.structure(0) {
                        if s.name().starts_with("video/x-h264") {
                            got_h264 = true;
                        }
                    }
                }
                if let Some(buffer) = sample.buffer() {
                    let is_delta = buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    if !is_delta {
                        got_keyframe = true;
                    }
                }
                if got_h264 && got_keyframe {
                    break;
                }
            }
            None => {
                if sink.is_eos() {
                    break;
                }
            }
        }
    }

    pipeline.stop();

    assert!(
        got_h264,
        "the idle-preview pipeline must emit H.264-typed samples on its appsink"
    );
    assert!(
        got_keyframe,
        "the idle-preview pipeline must emit at least one keyframe (non-delta AU) so a fresh consumer can decode"
    );
}

/// The pipeline releases its capture device (returns to NULL) on stop and again
/// on drop — the invariant the engine relies on to hand the device to the program
/// pipeline when a stream starts.
#[test]
fn idle_preview_stops_cleanly_and_is_idempotent() {
    if gst::init().is_err() {
        eprintln!("SKIP idle_preview_live: gstreamer init failed");
        return;
    }
    if gst::ElementFactory::find("videotestsrc").is_none()
        || gst::ElementFactory::find("x264enc").is_none()
    {
        eprintln!("SKIP idle_preview_live: missing element");
        return;
    }

    let source = SourceSpec::build(InputKind::TestPattern {
        resolution: Resolution::P720,
        framerate: Framerate::F30,
    });
    let spec = prune_to_appsink(&build_idle_preview_spec(
        &source,
        None,
        &IdlePreviewSpec::default(),
    ));
    let pipeline = IdlePreviewPipeline::realize(&spec).expect("realize");

    // A healthy videotestsrc pipeline reaches PLAYING (no capture to be busy) —
    // the classification the engine maps onto the applied-source success path.
    assert_eq!(
        pipeline.play_bounded(Duration::from_secs(2)),
        PlayOutcome::Playing,
        "a healthy idle pipeline classifies as Playing, not Busy/Failed"
    );

    // The BOUNDED-NULL suspend releases the device within the join (item 6): the
    // engine's capture-lease handoff relies on this returning true before the
    // program graph opens the same device.
    assert!(
        pipeline.stop_bounded(Duration::from_secs(3)),
        "stop_bounded reaches NULL within the bound (device released)"
    );
    // Second stop is a no-op, not a panic — teardown/handoff can double-fire.
    pipeline.stop();
    assert_eq!(
        pipeline.pipeline().current_state(),
        gst::State::Null,
        "the idle preview pipeline must be at NULL after stop (device released)"
    );
}
