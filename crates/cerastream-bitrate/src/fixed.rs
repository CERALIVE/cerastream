// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! Fixed balancer: port of ceracoder `balancer_fixed.c`. Emits `max_bitrate`
//! (rounded to 100 Kbps) unconditionally, ignoring network conditions.

use crate::balancer::{Balancer, BalancerInput, BalancerOutput};
use crate::config::BalancerConfig;
use crate::constants::BITRATE_ROUNDING_BPS;

#[derive(Debug, Clone, Copy)]
pub struct Fixed {
    fixed_bitrate: i32,
}

impl Fixed {
    #[must_use]
    pub fn new(config: &BalancerConfig) -> Self {
        Self {
            fixed_bitrate: config.max_bitrate / BITRATE_ROUNDING_BPS * BITRATE_ROUNDING_BPS,
        }
    }
}

impl Balancer for Fixed {
    fn step(&mut self, input: &BalancerInput) -> BalancerOutput {
        BalancerOutput {
            new_bitrate: self.fixed_bitrate,
            throughput: 0.0,
            rtt: input.rtt as i32,
            rtt_th_min: 0,
            rtt_th_max: 0,
            bs: input.buffer_size,
            bs_th1: 0,
            bs_th2: 0,
            bs_th3: 0,
        }
    }
}
