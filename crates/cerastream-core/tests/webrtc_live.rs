//! Live `webrtcbin` consumer behaviour (Task 30): attach the remote-preview
//! consumer, feed it Task 27's shared access units, and prove the two load-bearing
//! guarantees against a real graph —
//!   1. **Attach**: every `webrtcbin` element is present in the running graph and
//!      the consumer accepts shared-leg access units.
//!   2. **Detach (no leak)**: after the session ends, the `webrtcbin` element is
//!      removed from the graph *and freed* (a weak reference no longer upgrades),
//!      so CPU returns to baseline with no leaked elements.
//!
//! Runs for real where `webrtcbin` (gst-plugins-bad) is installed; **skips** (does
//! not fail) when it is absent — mirroring the preview-leg factory-missing skip.
//! Evidence goes to `CERASTREAM_EVIDENCE_WEBRTC_LIVE` when set (never names the
//! scratch dir — Rule D).

#![cfg(feature = "webrtc")]

use cerastream_core::preview::framing::AccessUnit;
use cerastream_core::preview::{StunConfig, WebrtcConsumer, WEBRTC_ELEMENT_NAMES};
use gstreamer as gst;
use gstreamer::prelude::*;

fn synthetic_keyframe() -> Vec<u8> {
    let sps = [0x67u8, 0x64, 0x00, 0x28, 0xac, 0xd9];
    let pps = [0x68u8, 0xee, 0x3c, 0x80];
    let idr = [0x65u8, 0x88, 0x84, 0x00, 0x10];
    let mut au = Vec::new();
    for nal in [&sps[..], &pps[..], &idr[..]] {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(nal);
    }
    au
}

#[test]
fn webrtc_consumer_attaches_and_detaches_without_leak() {
    gst::init().expect("gst init");

    if gst::ElementFactory::find("webrtcbin").is_none() {
        eprintln!(
            "SKIP webrtc_live: 'webrtcbin' (gst-plugins-bad) not installed; \
             pure signaling/cap/ICE contract is covered by webrtc_signaling.rs"
        );
        return;
    }

    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach webrtc consumer");

    // Attach: every webrtcbin element is present in the running graph.
    let pipeline = consumer.pipeline();
    for name in WEBRTC_ELEMENT_NAMES {
        assert!(
            pipeline.by_name(name).is_some(),
            "attached graph is missing '{name}'"
        );
    }

    // The consumer accepts shared-leg access units (no second encode).
    consumer
        .push_au(&AccessUnit::new(true, 0, synthetic_keyframe()))
        .expect("push shared-leg access unit");

    // A weak reference proves removal-and-free after the session ends.
    let weak = consumer.webrtcbin().downgrade();
    assert!(weak.upgrade().is_some(), "webrtcbin live while attached");

    consumer.detach();

    assert!(
        weak.upgrade().is_none(),
        "webrtcbin must be removed from the graph and freed after session end"
    );

    let evidence = format!(
        "TASK 30 — live webrtcbin consumer: attach + detach (no leak)\n\
         ============================================================\n\
         webrtcbin element available     : yes\n\
         attached graph elements         : {:?} (all present)\n\
         shared-leg access unit accepted : yes (no second encode)\n\
         webrtcbin after detach          : freed (weak ref no longer upgrades)\n",
        WEBRTC_ELEMENT_NAMES,
    );
    eprintln!("{evidence}");
    if let Ok(path) = std::env::var("CERASTREAM_EVIDENCE_WEBRTC_LIVE") {
        std::fs::write(path, evidence).expect("write evidence");
    }
}
