//! The four concrete [`PlatformProfile`] implementations and the `match`-based
//! selector.
//!
//! GUARDRAIL: selection is trait objects + `match` ONLY. No registry, no
//! dynamic plugin loading, no capability-negotiation protocol
//! (`docs/ARCHITECTURE.md` §8).
//!
//! Per-platform data is sourced from the ceracoder `PipelineBuilder` builders
//! (`ceracoder/bindings/typescript/src/pipeline/*-builder.ts`) and verified
//! against the golden fixtures under `tests/fixtures/pipelines/`. Each encoder's
//! representative static properties are the 1080p variant's values (see the
//! fixture cited in the per-platform expectation tests).

use crate::types::{
    BitrateProperty, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, UnknownPlatform,
};

const VENC_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    unit: BitrateUnit::BitsPerSecond,
};

const VENC_KBPS: BitrateProperty = BitrateProperty {
    element_name: "venc_kbps",
    unit: BitrateUnit::KilobitsPerSecond,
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

impl PlatformProfile for Jetson {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Jetson
    }
    fn h265_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "nvv4l2h265enc",
            codec: Codec::H265,
            bitrate: VENC_BPS,
            static_properties: &[
                ("control-rate", "1"),
                ("qp-range", "28,50:0,36:0,50"),
                ("iframeinterval", "60"),
                ("preset-level", "4"),
                ("maxperf-enable", "true"),
                ("EnableTwopassCBR", "true"),
                ("insert-sps-pps", "true"),
            ],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "nvv4l2h264enc",
            codec: Codec::H264,
            bitrate: VENC_BPS,
            static_properties: &[
                ("control-rate", "1"),
                ("maxperf-enable", "true"),
                ("insert-sps-pps", "true"),
            ],
        }
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &["nvvidconv"]
    }
    fn source_caps_preference(&self) -> &'static str {
        "video/x-raw(memory:NVMM)"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: Resolution::UHD_4K,
        }
    }
}

impl PlatformProfile for Rk3588 {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Rk3588
    }
    fn h265_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "mpph265enc",
            codec: Codec::H265,
            bitrate: VENC_BPS,
            static_properties: &[
                ("zero-copy-pkt", "0"),
                ("qp-max", "51"),
                ("gop", "120"),
                ("width", "1920"),
                ("height", "1080"),
            ],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "mpph264enc",
            codec: Codec::H264,
            bitrate: VENC_BPS,
            static_properties: &[("zero-copy-pkt", "0"), ("qp-max", "51"), ("gop", "120")],
        }
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        // RK3588 scales inside the encoder (width/height properties); no
        // separate convert/scale element on the encode side of the fixtures.
        &[]
    }
    fn source_caps_preference(&self) -> &'static str {
        "video/x-raw,format=NV12"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: Resolution::UHD_4K,
        }
    }
}

impl PlatformProfile for N100 {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::N100
    }
    fn h265_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "qsvh265enc",
            codec: Codec::H265,
            bitrate: VENC_KBPS,
            static_properties: &[
                ("gop-size", "60"),
                ("rate-control", "1"),
                ("target-usage", "7"),
                ("low-latency", "true"),
            ],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "qsvh264enc",
            codec: Codec::H264,
            bitrate: VENC_KBPS,
            static_properties: &[
                ("rate-control", "1"),
                ("target-usage", "7"),
                ("low-latency", "true"),
            ],
        }
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &["videoconvert"]
    }
    fn source_caps_preference(&self) -> &'static str {
        "video/x-raw,format=NV12"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_h265: true,
            hardware_accelerated: true,
            max_resolution: Resolution::HD_1080P,
        }
    }
}

impl PlatformProfile for Generic {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Generic
    }
    fn h265_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "x265enc",
            codec: Codec::H265,
            bitrate: VENC_KBPS,
            static_properties: &[("speed-preset", "2"), ("key-int-max", "60")],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "x264enc",
            codec: Codec::H264,
            bitrate: VENC_KBPS,
            static_properties: &[("speed-preset", "2"), ("key-int-max", "60")],
        }
    }
    fn default_encoder(&self) -> EncoderSpec {
        // The generic corpus is software H.264 (`x264enc`); x265enc has no
        // fixture, so the default encode path is H.264.
        self.h264_encoder()
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &["videoconvert"]
    }
    fn source_caps_preference(&self) -> &'static str {
        "video/x-raw"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_h265: true,
            hardware_accelerated: false,
            max_resolution: Resolution::HD_1080P,
        }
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
