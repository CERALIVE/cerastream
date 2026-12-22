//! Live audio `fallbackswitch` integration for the switching engine (`gst`
//! feature) — the audio mirror of `switching_live.rs`.
//!
//! Asserts the three contracts Task 17 adds:
//!
//!   1. **≥2-source gate** — a lone audio source never builds a switcher, so a
//!      single-source program keeps the linear audio chain that is byte-identical
//!      to the golden corpus.
//!   2. **Caps-locked legs** — every leg presents the identical normalized caps
//!      to the switch (the #1 invariant: differing source caps never reach the
//!      encoder).
//!   3. **Encoder caps stable across switch** — across many manual switches the
//!      audio encoder negotiates exactly one caps; it never renegotiates.

#![cfg(feature = "gst")]

use std::str::FromStr;
use std::time::{Duration, Instant};

use cerastream_core::switching::audio_graph::{AudioSwitchGraph, DEFAULT_AUDIO_CAPS};
use cerastream_core::switching::AudioSwitchGraphBuilder;
use cerastream_testkit::skip;
use gstreamer::prelude::*;

const TIMEOUT_MS: u64 = 200;

/// Build a two-leg audio graph, skipping the test if a required plugin is absent.
fn build_two_leg() -> Option<AudioSwitchGraph> {
    if gstreamer::init().is_err() {
        skip!("switching_audio: gstreamer init failed");
        return None;
    }
    let built = AudioSwitchGraph::builder(DEFAULT_AUDIO_CAPS)
        .timeout_ms(TIMEOUT_MS)
        .encoder(true)
        .add_test_tone("a", "sine")
        .and_then(|b| b.add_test_tone("b", "ticks"))
        .and_then(AudioSwitchGraphBuilder::build);
    match built {
        Ok(g) => Some(g),
        Err(e) => {
            skip!("switching_audio: cannot build graph ({e})");
            None
        }
    }
}

/// Spin until `cond` is true or `budget` elapses.
fn wait_until(budget: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

#[test]
fn single_audio_source_does_not_build_a_switcher() {
    if gstreamer::init().is_err() {
        skip!("switching_audio: gstreamer init failed");
        return;
    }
    let lone = AudioSwitchGraph::builder(DEFAULT_AUDIO_CAPS)
        .add_test_tone("solo", "sine")
        .and_then(AudioSwitchGraphBuilder::build);
    assert!(
        lone.is_err(),
        "a lone audio source must not get a switcher (single source keeps the golden linear chain)"
    );
}

#[test]
fn multi_source_audio_graph_builds_with_caps_locked_legs() {
    let Some(graph) = build_two_leg() else {
        return;
    };
    let expected = gstreamer::Caps::from_str(DEFAULT_AUDIO_CAPS).expect("default audio caps parse");

    let mut capsfilters = 0;
    let mut it = graph.pipeline().iterate_elements();
    while let Ok(Some(el)) = it.next() {
        if el.factory().map(|f| f.name()) == Some("capsfilter".into()) {
            let caps = el.property::<gstreamer::Caps>("caps");
            assert!(
                caps.is_equal_fixed(&expected),
                "every audio leg must present the identical locked caps, got {caps}"
            );
            capsfilters += 1;
        }
    }
    assert_eq!(capsfilters, 2, "two caps-normalized audio legs");
    graph.stop();
}

#[test]
fn encoder_caps_stable_across_switch() {
    let Some(graph) = build_two_leg() else {
        return;
    };
    graph
        .play(Duration::from_secs(5))
        .expect("pipeline reaches PLAYING");

    assert!(
        wait_until(Duration::from_secs(5), || graph.buffers() > 15),
        "no output buffers after warmup"
    );

    let switches = 10;
    for i in 0..switches {
        let target = if i % 2 == 0 { "b" } else { "a" };
        graph.set_active(target).expect("active leg exists");
        assert!(
            wait_until(Duration::from_secs(2), || graph.switch_settled()),
            "switch {i} -> {target} never produced a post-switch buffer"
        );
    }

    let samples = graph.samples();
    assert_eq!(samples.len(), switches, "every switch must be measured");

    let caps_seen = graph.encoder_caps_seen();
    assert_eq!(
        caps_seen.len(),
        1,
        "encoder must negotiate exactly one caps across switches, saw: {caps_seen:?}"
    );

    let errors = graph.drain_bus_errors();
    assert!(errors.is_empty(), "bus errors during switching: {errors:?}");

    graph.stop();
    eprintln!(
        "switching_audio: {switches} switches, encoder caps stable ({}), 0 bus errors",
        caps_seen[0]
    );
}
