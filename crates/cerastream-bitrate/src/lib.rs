// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2020 BELABOX project
// Copyright (C) 2026 CERALIVE
//! cerastream-bitrate — the 20 ms bitrate-control loop.
//!
//! A bit-for-bit port of ceracoder's C bitrate controller: the `adaptive`, `fixed`, and
//! `aimd` balancers, the runner that selects between them, and the Kbps→bps config
//! conversion. The math is intentionally identical to the original so behaviour carries
//! over unchanged (see this crate's `README.md` for the parity contract).
//!
//! The crate is decoupled from libsrt: [`LinkStats`] is the transport-facing input type,
//! adapted to the parity [`BalancerInput`] via [`LinkStats::into_balancer_input`].

mod adaptive;
mod aimd;
mod balancer;
mod clock;
mod config;
mod constants;
mod fixed;
mod runner;
mod stats;

pub use adaptive::Adaptive;
pub use aimd::Aimd;
pub use balancer::{Balancer, BalancerInput, BalancerKind, BalancerOutput};
pub use clock::{Clock, ManualClock, MonotonicClock};
pub use config::{kbps_to_bps, AdaptiveConfig, AimdConfig, BalancerConfig, Config};
pub use constants::BITRATE_UPDATE_INTERVAL_MS;
pub use fixed::Fixed;
pub use runner::{BalancerRunner, RunnerError};
pub use stats::{LinkStats, StatsWarning};

/// Crate version (CalVer). Kept so the `cerastream` bin can report a coherent build
/// string (the scaffold banner names every crate).
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
