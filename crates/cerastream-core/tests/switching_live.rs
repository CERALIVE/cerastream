//! Live `fallbackswitch` integration for the switching engine (`gst` feature).
//!
//! Builds a two-leg `videotestsrc` graph through a real `fallbackswitch` into an
//! `x264enc` terminal and asserts the two contracts that can only be proven on a
//! running pipeline:
//!
//!   1. **Glitch-free manual switch** — every `switch_gap_ms` at the switch src
//!      pad is ≤ 67 ms (2 frames @ 30 fps), with zero bus errors. The gap is in
//!      running time: a loaded host may forward a contiguous frame late, which
//!      is not a glitch; a dropped frame at the switch still widens the gap.
//!   2. **Failover policy** — starving the active leg drives its `fallbackswitch`
//!      health to unhealthy; the engine fails over to the fallback, output keeps
//!      flowing, and a recovered source does **not** steal the program back.
//!
//! Failover is exercised root-free (no `v4l2loopback`): a leg drop-gate produces
//! exactly the missed-frame condition a yanked capture device would.

#![cfg(feature = "gst")]

use std::time::{Duration, Instant};

use cerastream_core::switching::graph::SwitchGraph;
use cerastream_core::switching::{SwitchEngine, SwitchEvent, SwitchPolicy};
use cerastream_testkit::skip;

const FRAME_BUDGET_MS: f64 = 67.0;
const OUTPUT_CAPS: &str = "video/x-raw,format=I420,width=320,height=240,framerate=30/1";
const TIMEOUT_MS: u64 = 200;

/// Build the two-leg graph, skipping the test if a required plugin is absent.
fn build_two_leg() -> Option<SwitchGraph> {
    if gstreamer::init().is_err() {
        skip!("switching_live: gstreamer init failed");
        return None;
    }
    let built = SwitchGraph::builder(OUTPUT_CAPS)
        .timeout_ms(TIMEOUT_MS)
        .encoder(true)
        .add_test_pattern("a", "ball")
        .and_then(|b| b.add_test_pattern("b", "smpte"))
        .and_then(cerastream_core::switching::SwitchGraphBuilder::build);
    match built {
        Ok(g) => Some(g),
        Err(e) => {
            skip!("switching_live: cannot build graph ({e})");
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
fn manual_switch_gap_stays_within_two_frames() {
    let Some(graph) = build_two_leg() else {
        return;
    };
    graph
        .play(Duration::from_secs(5))
        .expect("pipeline reaches PLAYING");

    // Warm up: wait for steady output before measuring switches.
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
    let max_gap = samples.iter().fold(0.0_f64, |m, s| m.max(s.gap_ms));
    for s in &samples {
        assert!(
            s.gap_ms <= FRAME_BUDGET_MS,
            "switch {} -> {} gap {:.2}ms exceeds {FRAME_BUDGET_MS}ms budget",
            s.index,
            s.target,
            s.gap_ms
        );
    }

    let errors = graph.drain_bus_errors();
    assert!(errors.is_empty(), "bus errors during switching: {errors:?}");

    graph.stop();
    eprintln!("switching_live: {switches} switches, max gap {max_gap:.2}ms, 0 bus errors");
}

#[test]
fn failover_continues_output_and_does_not_switch_back() {
    let Some(graph) = build_two_leg() else {
        return;
    };
    graph
        .play(Duration::from_secs(5))
        .expect("pipeline reaches PLAYING");

    // Engine policy mirror of the live graph (a active, b hot standby).
    let mut engine = SwitchEngine::new(SwitchPolicy::with_timeout(TIMEOUT_MS));
    engine.add_source("a").unwrap();
    engine.add_source("b").unwrap();
    engine.pre_rolled("a").unwrap();
    engine.pre_rolled("b").unwrap();
    engine.switch_to("a").unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || graph.buffers() > 15
            && graph.leg_is_healthy("b") == Some(true)),
        "standby leg never became healthy"
    );
    assert_eq!(graph.active_id().as_deref(), Some("a"));
    let before = graph.buffers();

    // Kill the active source: starve leg a -> fallbackswitch marks it unhealthy.
    graph.start_dropping("a");
    assert!(
        wait_until(Duration::from_millis(TIMEOUT_MS + 400), || {
            graph.leg_is_healthy("a") == Some(false)
        }),
        "active leg never went unhealthy after starvation"
    );

    // Engine drives the failover; apply its SwitchOccurred to the live graph.
    let events = engine.source_lost("a").expect("source_lost");
    let lost_idx = events
        .iter()
        .position(|e| matches!(e, SwitchEvent::SourceLost { id } if id == "a"));
    let switch_idx = events
        .iter()
        .position(|e| matches!(e, SwitchEvent::SwitchOccurred { .. }));
    assert!(
        lost_idx < switch_idx,
        "SourceLost must precede SwitchOccurred: {events:?}"
    );
    for e in &events {
        if let SwitchEvent::SwitchOccurred { to, .. } = e {
            graph.set_active(to).expect("failover target exists");
        }
    }
    assert_eq!(engine.active(), Some("b"));
    assert_eq!(graph.active_id().as_deref(), Some("b"));

    // Output continues from the fallback within the failover budget + 2 frames.
    let budget = Duration::from_millis(TIMEOUT_MS + 67);
    assert!(
        wait_until(budget, || graph.buffers() > before + 2),
        "output stalled after failover"
    );

    // Source returns: recovered, but the program stays on b (no auto-switch-back).
    graph.stop_dropping("a");
    assert!(
        wait_until(Duration::from_secs(3), || {
            graph.leg_is_healthy("a") == Some(true)
        }),
        "leg a never recovered health"
    );
    engine.source_reattached("a").unwrap();
    let recovered = engine.pre_rolled("a").unwrap();
    assert!(
        recovered.contains(&SwitchEvent::SourceRecovered { id: "a".into() }),
        "expected SourceRecovered for the returned source"
    );
    assert_eq!(engine.active(), Some("b"), "must not auto-switch back");
    assert_eq!(graph.active_id().as_deref(), Some("b"));

    let errors = graph.drain_bus_errors();
    assert!(errors.is_empty(), "bus errors during failover: {errors:?}");

    graph.stop();
}
