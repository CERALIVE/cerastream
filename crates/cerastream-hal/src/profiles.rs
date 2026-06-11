//! The four concrete [`PlatformProfile`] implementations and the `match`-based
//! selector.
//!
//! GUARDRAIL: selection is trait objects + `match` ONLY. No registry, no
//! dynamic plugin loading, no capability-negotiation protocol
//! (`docs/ARCHITECTURE.md` §8).
//!
//! RED phase: the per-platform impls below return deliberately-wrong stub data
//! so the expectation tests fail first. The real platform data lands in the
//! GREEN commit.

use crate::types::{
    BitrateProperty, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, UnknownPlatform,
};

/// NVIDIA Jetson profile — `nvv4l2*` encoders, NVMM memory, bits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Jetson;

/// Rockchip RK3588 profile — `mpp*` encoders, in-encoder scaling, bits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rk3588;

/// Intel N100 profile — `qsv*` encoders, NV12, kilobits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct N100;

/// Software fallback profile — `x26x` encoders, no hardware accel, kbit/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Generic;

/// RED stub: deliberately wrong data so the per-platform expectation and
/// corpus-scan tests fail before the real implementation lands.
fn stub_encoder(codec: Codec) -> EncoderSpec {
    EncoderSpec {
        element: "stub-unset",
        codec,
        bitrate: BitrateProperty {
            element_name: "stub-unset",
            unit: BitrateUnit::BitsPerSecond,
        },
        static_properties: &[],
    }
}

fn stub_caps() -> Capabilities {
    Capabilities {
        supports_h265: false,
        hardware_accelerated: false,
        max_resolution: Resolution {
            width: 0,
            height: 0,
        },
    }
}

impl PlatformProfile for Jetson {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Jetson
    }
    fn h265_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H265)
    }
    fn h264_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H264)
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &[]
    }
    fn source_caps_preference(&self) -> &'static str {
        ""
    }
    fn capabilities(&self) -> Capabilities {
        stub_caps()
    }
}

impl PlatformProfile for Rk3588 {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Rk3588
    }
    fn h265_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H265)
    }
    fn h264_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H264)
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &[]
    }
    fn source_caps_preference(&self) -> &'static str {
        ""
    }
    fn capabilities(&self) -> Capabilities {
        stub_caps()
    }
}

impl PlatformProfile for N100 {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::N100
    }
    fn h265_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H265)
    }
    fn h264_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H264)
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &[]
    }
    fn source_caps_preference(&self) -> &'static str {
        ""
    }
    fn capabilities(&self) -> Capabilities {
        stub_caps()
    }
}

impl PlatformProfile for Generic {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Generic
    }
    fn h265_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H265)
    }
    fn h264_encoder(&self) -> EncoderSpec {
        stub_encoder(Codec::H264)
    }
    fn default_encoder(&self) -> EncoderSpec {
        self.h264_encoder()
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &[]
    }
    fn source_caps_preference(&self) -> &'static str {
        ""
    }
    fn capabilities(&self) -> Capabilities {
        stub_caps()
    }
}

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
/// Returns [`UnknownPlatform`] when the identity matches none of the four
/// known platforms — no panic, no silent generic fallback.
pub fn profile_for(identity: &str) -> Result<Box<dyn PlatformProfile>, UnknownPlatform> {
    HardwareKind::from_identity(identity).map(profile)
}
