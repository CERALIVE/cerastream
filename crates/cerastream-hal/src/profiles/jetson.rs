//! NVIDIA Jetson profile — `nvv4l2*` encoders, NVMM memory, bits/second.

use super::VENC_BPS;
use crate::source_kinds::JETSON_SOURCE_KINDS;
use crate::types::{
    BitrateRange, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, VideoSourceDescriptor,
};

/// NVIDIA Jetson profile — `nvv4l2*` encoders, NVMM memory, bits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Jetson;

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
            input_formats: &["NV12"],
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
            input_formats: &["NV12"],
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
            max_framerate: 60,
            bitrate_range: BitrateRange {
                min: 500_000,
                max: 20_000_000,
                unit: BitrateUnit::BitsPerSecond,
            },
        }
    }
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor] {
        JETSON_SOURCE_KINDS
    }
}
