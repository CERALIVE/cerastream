// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! Pathological transport readings must not panic the bitrate loop. The conversion
//! repairs the input (saturated buffer, missing/non-finite signals), reports the repair
//! via typed [`StatsWarning`]s, and the balancer output stays clamped and 100 Kbps-rounded.

use cerastream_bitrate::{BalancerKind, BalancerRunner, Config, LinkStats, StatsWarning};

#[test]
fn pathological_stats_no_panic_clamped_and_warned() {
    let cfg = Config {
        min_bitrate: 500,
        max_bitrate: 6000,
        balancer: BalancerKind::Adaptive,
        ..Config::default()
    };
    let mut runner = BalancerRunner::new(&cfg, None, 2000, 1316).expect("runner init");

    let stats = LinkStats {
        rtt_ms: 0.0,
        snd_buf: u64::MAX,
        send_rate_mbps: 0.0,
        loss: None,
        ack_total: 0,
    };

    let (input, warnings) = stats.into_balancer_input(20);
    assert!(warnings.contains(&StatsWarning::SndBufClamped {
        original: u64::MAX,
        clamped: i32::MAX,
    }));
    assert!(warnings.contains(&StatsWarning::MissingLoss));
    assert_eq!(input.buffer_size, i32::MAX);

    let mut timestamp = 20u64;
    for _ in 0..10 {
        let (input, _warnings) = stats.into_balancer_input(timestamp);
        let out = runner.step(&input);

        assert!(out.new_bitrate >= cfg.min_bitrate * 1000);
        assert!(out.new_bitrate <= cfg.max_bitrate * 1000);
        assert_eq!(out.new_bitrate % 100_000, 0);

        timestamp += 20;
    }
}

#[test]
fn non_finite_rtt_and_send_rate_warn_and_substitute() {
    let stats = LinkStats {
        rtt_ms: f64::NAN,
        snd_buf: 42,
        send_rate_mbps: f64::INFINITY,
        loss: Some(7),
        ack_total: 3,
    };

    let (input, warnings) = stats.into_balancer_input(100);

    assert!(warnings.contains(&StatsWarning::NonFiniteRtt));
    assert!(warnings.contains(&StatsWarning::NonFiniteSendRate));
    assert_eq!(input.rtt, 0.0);
    assert_eq!(input.send_rate_mbps, 0.0);
    assert_eq!(input.buffer_size, 42);
    assert_eq!(input.pkt_loss_total, 7);
}
