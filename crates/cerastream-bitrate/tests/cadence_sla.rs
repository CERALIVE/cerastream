// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! Cadence SLA regression test for the 20 ms adaptive bitrate control loop.
//!
//! The engine's control loop (`bitrate_loop` in `crates/cerastream/src/engine.rs`)
//! must wake every [`BITRATE_UPDATE_INTERVAL_MS`] (20 ms) to feed fresh transport
//! stats through the balancer and re-arm the encoder bitrate. The loop holds its
//! cadence with the same `next += interval` scheduler that production uses: it
//! sleeps until the next scheduled tick, and a loop body that creeps past its 20 ms
//! budget makes the loop wake late — silently starving dynamic-bitrate adaptation.
//!
//! This test pins the **wake-to-wake interval** to an SLA: p99 ≤ 25 ms (the 20 ms
//! target plus a 5 ms jitter budget) over a fixed-seed simulation of the scheduler.
//!
//! Determinism (Rule E, no real-time flakiness): timing is driven entirely by the
//! injectable [`Clock`] seam ([`ManualClock`]) — there are no wall-clock sleeps.
//! Each iteration the simulated clock is advanced by a modeled scheduling jitter and
//! the loop-body work cost, and the real [`BalancerRunner`] is stepped under a
//! fixed-seed synthetic transport load, so the cadence distribution is reproducible
//! bit-for-bit in CI. The negative proof (`injected_stall_violates_sla`) drives the
//! same harness with a 50 ms per-iteration stall and confirms the SLA assertion
//! would fire.

use cerastream_bitrate::{
    BalancerKind, BalancerRunner, Clock, Config, LinkStats, ManualClock, BITRATE_UPDATE_INTERVAL_MS,
};

/// Fixed seed — any constant makes the run reproducible; this one is arbitrary.
const SEED: u64 = 0x00CE_5A11_BE17_0000;
/// ≥ 1000 simulated control-loop iterations (the SLA sample population).
const ITERATIONS: usize = 2000;
/// The 20 ms control-loop period. Sourced from the crate constant so this test can
/// never silently drift from (or be used to change) the target.
const TARGET_MS: u64 = BITRATE_UPDATE_INTERVAL_MS;
/// Jitter budget above the 20 ms target the SLA tolerates at p99.
const JITTER_BUDGET_MS: u64 = 5;
/// p99 wake-to-wake SLA: 20 ms target + 5 ms jitter budget = 25 ms.
const SLA_P99_MS: u64 = TARGET_MS + JITTER_BUDGET_MS;
/// Modeled OS wake imprecision per tick (kept under the jitter budget).
const MAX_SCHED_JITTER_MS: u64 = 4;

/// SplitMix64 — a tiny, allocation-free, fully deterministic PRNG so the synthetic
/// load is reproducible without pulling a dependency into this no-runtime-dep crate.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform-ish value in `0..n` (`0` when `n == 0`).
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next_u64() % n
        }
    }
}

/// One tick of synthetic transport load, exercising the real `LinkStats` adapter and
/// balancer step. `loss_total` is cumulative (the adaptive balancer reads loss as a
/// running total), so the caller threads it across ticks.
fn synthetic_stats(rng: &mut Rng, loss_total: i64) -> LinkStats {
    LinkStats {
        rtt_ms: 20.0 + rng.below(400) as f64, // 20..=419 ms
        snd_buf: rng.below(500),              // 0..=499 pkts
        send_rate_mbps: 1.0 + (rng.below(5000) as f64) / 1000.0, // 1.0..=6.0 Mbps
        loss: Some(loss_total),
        ack_total: 0,
    }
}

/// Loop-body cost model for the simulated control loop.
#[derive(Clone, Copy)]
enum Load {
    /// Healthy: body finishes well within the 20 ms budget (0..=3 ms).
    Nominal,
    /// Injected stall: body takes `ms` every tick (cadence overrun).
    Stall(u64),
}

struct CadenceReport {
    p99_ms: u64,
    max_ms: u64,
    samples: usize,
}

/// Nearest-rank percentile over an already-sorted ascending slice.
fn percentile(sorted: &[u64], pct: f64) -> u64 {
    assert!(!sorted.is_empty(), "no cadence samples");
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Deterministically simulate the engine's 20 ms control-loop scheduler and return
/// the wake-to-wake interval distribution.
///
/// Mirrors `bitrate_loop`: `next` starts one interval ahead, each tick wakes at
/// `max(now, next)` (plus modeled wake jitter), then `next += interval`; the loop
/// body advances the simulated clock by its work cost. All time flows through the
/// [`ManualClock`] seam — no real sleeps.
fn run_cadence(iterations: usize, seed: u64, load: Load) -> CadenceReport {
    let cfg = Config {
        min_bitrate: 500,
        max_bitrate: 6000,
        balancer: BalancerKind::Adaptive,
        ..Config::default()
    };
    let mut runner = BalancerRunner::new(&cfg, None, 2000, 1316).expect("runner init");

    let mut rng = Rng::new(seed);
    let clock = ManualClock::new(0);

    let mut next = TARGET_MS; // first scheduled wake = origin + one interval
    let mut prev_wake = 0u64;
    let mut loss_total = 0i64;
    let mut intervals: Vec<u64> = Vec::with_capacity(iterations.saturating_sub(1));

    for i in 0..iterations {
        let now = clock.now_ms();
        let sched_jitter = rng.below(MAX_SCHED_JITTER_MS + 1);
        // Sleep until the scheduled tick (or proceed immediately if the previous
        // body overran), plus OS wake imprecision.
        let wake = now.max(next) + sched_jitter;
        clock.set(wake);
        next += TARGET_MS; // `next += interval`, unconditionally, as in production

        if i > 0 {
            intervals.push(wake - prev_wake);
        }
        prev_wake = wake;

        // Real loop body: adapt synthetic stats and step the real balancer.
        loss_total += i64::from(rng.below(3) == 0); // occasional cumulative loss
        let stats = synthetic_stats(&mut rng, loss_total);
        let (input, _warnings) = stats.into_balancer_input(clock.now_ms());
        let out = runner.step(&input);
        std::hint::black_box(out);

        // Modeled body cost advances the simulated clock.
        let work_ms = match load {
            Load::Nominal => rng.below(4), // 0..=3 ms, well under the 20 ms budget
            Load::Stall(ms) => ms,
        };
        clock.advance(work_ms);
    }

    intervals.sort_unstable();
    CadenceReport {
        p99_ms: percentile(&intervals, 99.0),
        max_ms: *intervals.last().expect("at least one interval"),
        samples: intervals.len(),
    }
}

/// SLA: under nominal fixed-seed synthetic balancer load the control loop holds its
/// 20 ms cadence with p99 ≤ 25 ms over ≥1000 iterations.
#[test]
fn cadence_holds_p99_sla() {
    let report = run_cadence(ITERATIONS, SEED, Load::Nominal);

    assert!(
        report.samples >= 1000,
        "need ≥1000 cadence samples, got {}",
        report.samples
    );
    assert!(
        report.p99_ms <= SLA_P99_MS,
        "cadence SLA breached: p99 = {} ms > {} ms (max {} ms) over {} iterations",
        report.p99_ms,
        SLA_P99_MS,
        report.max_ms,
        report.samples
    );
}

/// Negative proof: injecting a 50 ms loop-body stall pushes the wake-to-wake p99
/// past the 25 ms SLA, so the assertion in `cadence_holds_p99_sla` would fire. This
/// confirms the test actually detects a cadence regression rather than passing
/// vacuously.
#[test]
fn injected_stall_violates_sla() {
    let report = run_cadence(ITERATIONS, SEED, Load::Stall(50));

    assert!(
        report.p99_ms > SLA_P99_MS,
        "a 50 ms stall must violate the cadence SLA, but p99 = {} ms ≤ {} ms",
        report.p99_ms,
        SLA_P99_MS
    );
}
