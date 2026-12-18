// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! AIMD balancer: port of ceracoder `balancer_aimd.c`. Additive increase,
//! multiplicative decrease, with an RTT-baseline congestion signal.

use crate::balancer::{Balancer, BalancerInput, BalancerOutput};
use crate::config::BalancerConfig;
use crate::constants::*;

#[derive(Debug, Clone, Copy)]
pub struct Aimd {
    min_bitrate: i32,
    max_bitrate: i32,
    cur_bitrate: i32,
    srt_latency: i32,

    incr_step: i32,
    decr_mult: f64,
    incr_interval: i32,
    decr_interval: i32,

    rtt_baseline: f64,

    next_incr: u64,
    next_decr: u64,
}

impl Aimd {
    pub(crate) fn retune(&mut self, min: i32, max: i32) {
        self.min_bitrate = min;
        self.max_bitrate = max;
        self.cur_bitrate = self.cur_bitrate.min(max).max(min);
    }

    #[must_use]
    pub fn new(config: &BalancerConfig) -> Self {
        Self {
            min_bitrate: config.min_bitrate,
            max_bitrate: config.max_bitrate,
            cur_bitrate: config.max_bitrate,
            srt_latency: config.srt_latency,

            incr_step: if config.aimd_incr_step > 0 {
                config.aimd_incr_step
            } else {
                AIMD_DEF_INCR_RATE
            },
            decr_mult: if config.aimd_decr_mult > 0.0 {
                config.aimd_decr_mult
            } else {
                AIMD_DEF_DECR_MULT
            },
            incr_interval: if config.aimd_incr_interval > 0 {
                config.aimd_incr_interval
            } else {
                AIMD_DEF_INCR_INTERVAL
            },
            decr_interval: if config.aimd_decr_interval > 0 {
                config.aimd_decr_interval
            } else {
                AIMD_DEF_DECR_INTERVAL
            },

            rtt_baseline: 0.0,
            next_incr: 0,
            next_decr: 0,
        }
    }
}

impl Balancer for Aimd {
    // Parity port of `aimd_step`; the `rtt_baseline == 0.0` first-sample sentinel and
    // the int truncations mirror the C exactly.
    #[allow(clippy::float_cmp)]
    fn step(&mut self, input: &BalancerInput) -> BalancerOutput {
        let rtt = input.rtt;

        // C keeps the first-sample init and the downward-adaptation case as separate
        // branches with the same body; merged here (identical result) to satisfy clippy.
        if self.rtt_baseline == 0.0 || rtt < self.rtt_baseline {
            self.rtt_baseline = rtt;
        } else {
            self.rtt_baseline =
                self.rtt_baseline * AIMD_RTT_BASELINE_EMA + rtt * (1.0 - AIMD_RTT_BASELINE_EMA);
        }

        let mut congested = false;
        let rtt_threshold = (self.rtt_baseline * AIMD_RTT_MULT) as i32;

        if rtt >= f64::from(self.srt_latency / 3) {
            self.cur_bitrate = self.min_bitrate;
            self.next_decr = input.timestamp + self.decr_interval as u64;
            congested = true;
        } else if rtt > f64::from(rtt_threshold) || input.buffer_size > AIMD_BS_THRESHOLD {
            congested = true;
        }

        if congested && input.timestamp > self.next_decr {
            self.cur_bitrate = (f64::from(self.cur_bitrate) * self.decr_mult) as i32;
            self.next_decr = input.timestamp + self.decr_interval as u64;
        } else if !congested && input.timestamp > self.next_incr {
            self.cur_bitrate = self.cur_bitrate.saturating_add(self.incr_step);
            self.next_incr = input.timestamp + self.incr_interval as u64;
        }

        self.cur_bitrate = self.max_bitrate.min(self.cur_bitrate).max(self.min_bitrate);

        let rounded_br = self.cur_bitrate / BITRATE_ROUNDING_BPS * BITRATE_ROUNDING_BPS;

        BalancerOutput {
            new_bitrate: rounded_br,
            throughput: 0.0,
            rtt: rtt as i32,
            rtt_th_min: self.rtt_baseline as i32,
            rtt_th_max: rtt_threshold,
            bs: input.buffer_size,
            bs_th1: AIMD_BS_THRESHOLD,
            bs_th2: AIMD_BS_THRESHOLD,
            bs_th3: AIMD_BS_THRESHOLD,
        }
    }
}
