// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! Algorithm interface ported from ceracoder `balancer.h`.
//!
//! [`BalancerInput`] and [`BalancerOutput`] are field-for-field equivalents of the C
//! `BalancerInput` / `BalancerOutput` structs, so the transcribed parity tests map 1:1
//! onto the original cmocka cases. All bitrates are bps.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BalancerInput {
    pub buffer_size: i32,
    pub rtt: f64,
    pub send_rate_mbps: f64,
    pub timestamp: u64,
    pub pkt_loss_total: i64,
    pub pkt_retrans_total: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BalancerOutput {
    pub new_bitrate: i32,
    pub throughput: f64,
    pub rtt: i32,
    pub rtt_th_min: i32,
    pub rtt_th_max: i32,
    pub bs: i32,
    pub bs_th1: i32,
    pub bs_th2: i32,
    pub bs_th3: i32,
}

pub trait Balancer {
    fn step(&mut self, input: &BalancerInput) -> BalancerOutput;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalancerKind {
    Adaptive,
    Fixed,
    Aimd,
}

impl BalancerKind {
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "adaptive" => Some(Self::Adaptive),
            "fixed" => Some(Self::Fixed),
            "aimd" => Some(Self::Aimd),
            _ => None,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Adaptive => "adaptive",
            Self::Fixed => "fixed",
            Self::Aimd => "aimd",
        }
    }
}
