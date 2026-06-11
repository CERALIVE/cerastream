//! The concrete [`PlatformProfile`] implementations — one file per platform —
//! and the `match`-based selector.
//!
//! GUARDRAIL: selection is trait objects + `match` ONLY. No registry, no
//! dynamic plugin loading, no capability-negotiation protocol
//! (`docs/ARCHITECTURE.md` §8).
//!
//! Per-platform data is sourced from the ceracoder `PipelineBuilder` builders
//! (retired 2026-06-11; preserved at github.com/CERALIVE/ceracoder) and verified
//! against the golden fixtures under `tests/fixtures/pipelines/`. Each encoder's
//! representative static properties are the 1080p variant's values (see the
//! fixture cited in the per-platform expectation tests).
//!
//! ADDING A PLATFORM: one new file + one `match` arm + one identity-parse arm —
//! the full runbook with validation steps is `docs/adding-a-platform.md`.

mod generic;
mod jetson;
mod n100;
mod rk3588;

pub use generic::Generic;
pub use jetson::Jetson;
pub use n100::N100;
pub use rk3588::Rk3588;

use crate::types::{BitrateProperty, BitrateUnit, HardwareKind, PlatformProfile, UnknownPlatform};

/// Hardware-encoder bitrate property: bits/second (`nvv4l2*`, `mpp*`).
pub(crate) const VENC_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    unit: BitrateUnit::BitsPerSecond,
};

/// Software/QSV-encoder bitrate property: kilobits/second (`x26x`, `qsv*`).
pub(crate) const VENC_KBPS: BitrateProperty = BitrateProperty {
    element_name: "venc_kbps",
    unit: BitrateUnit::KilobitsPerSecond,
};

/// Build the [`PlatformProfile`] for a known [`HardwareKind`].
///
/// This is the sole selection site — a `match`, never a registry (guardrail:
/// trait objects + `match` only).
#[must_use]
pub fn profile(kind: HardwareKind) -> Box<dyn PlatformProfile> {
    match kind {
        HardwareKind::Jetson => Box::new(Jetson),
        HardwareKind::Rk3588 => Box::new(Rk3588),
        HardwareKind::N100 => Box::new(N100),
        HardwareKind::Generic => Box::new(Generic),
    }
}

/// Parse a device setup-identity string and return its platform profile.
///
/// # Errors
///
/// Returns [`UnknownPlatform`] when the identity matches none of the known
/// platforms — no panic, no silent generic fallback.
pub fn profile_for(identity: &str) -> Result<Box<dyn PlatformProfile>, UnknownPlatform> {
    HardwareKind::from_identity(identity).map(profile)
}
