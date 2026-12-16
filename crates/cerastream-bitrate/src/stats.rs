// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! Transport-facing stats, decoupled from libsrt.
//!
//! [`LinkStats`] is what `cerastream-transport` hands the bitrate loop each tick. It
//! carries no libsrt types. [`LinkStats::into_balancer_input`] adapts it to the C-parity
//! [`BalancerInput`], hardening every field against pathological transport readings
//! (saturated buffer counts, non-finite RTT/rate, missing loss) and reporting what it
//! had to repair via typed [`StatsWarning`]s.

use crate::balancer::BalancerInput;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkStats {
    pub rtt_ms: f64,
    pub snd_buf: u64,
    pub send_rate_mbps: f64,
    pub loss: Option<i64>,
    pub ack_total: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsWarning {
    SndBufClamped { original: u64, clamped: i32 },
    NonFiniteRtt,
    NonFiniteSendRate,
    MissingLoss,
}

impl core::fmt::Display for StatsWarning {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SndBufClamped { original, clamped } => {
                write!(
                    f,
                    "snd_buf {original} exceeds i32 range, clamped to {clamped}"
                )
            }
            Self::NonFiniteRtt => write!(f, "non-finite rtt_ms, substituted 0.0"),
            Self::NonFiniteSendRate => write!(f, "non-finite send_rate_mbps, substituted 0.0"),
            Self::MissingLoss => write!(f, "loss unavailable this tick, treated as 0"),
        }
    }
}

impl LinkStats {
    /// Adapt to a [`BalancerInput`] at `timestamp` (ms). `loss` maps onto
    /// `pkt_loss_total`; there is no separate retransmission channel, so
    /// `pkt_retrans_total` is always 0 — the C algorithm only ever uses
    /// `loss_delta + retrans_delta`, so folding both into one channel is exact.
    #[must_use]
    pub fn into_balancer_input(self, timestamp: u64) -> (BalancerInput, Vec<StatsWarning>) {
        let mut warnings = Vec::new();

        let buffer_size = if self.snd_buf > i32::MAX as u64 {
            warnings.push(StatsWarning::SndBufClamped {
                original: self.snd_buf,
                clamped: i32::MAX,
            });
            i32::MAX
        } else {
            self.snd_buf as i32
        };

        let rtt = if self.rtt_ms.is_finite() {
            self.rtt_ms
        } else {
            warnings.push(StatsWarning::NonFiniteRtt);
            0.0
        };

        let send_rate_mbps = if self.send_rate_mbps.is_finite() {
            self.send_rate_mbps
        } else {
            warnings.push(StatsWarning::NonFiniteSendRate);
            0.0
        };

        let pkt_loss_total = match self.loss {
            Some(loss) => loss,
            None => {
                warnings.push(StatsWarning::MissingLoss);
                0
            }
        };

        let input = BalancerInput {
            buffer_size,
            rtt,
            send_rate_mbps,
            timestamp,
            pkt_loss_total,
            pkt_retrans_total: 0,
        };

        (input, warnings)
    }
}
