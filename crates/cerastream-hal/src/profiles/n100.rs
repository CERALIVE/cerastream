//! Intel N100 profile — `qsv*` encoders, NV12, kilobits/second.

use super::VENC_KBPS;
use crate::source_kinds::N100_SOURCE_KINDS;
use crate::types::{
    BitrateRange, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, VideoSourceDescriptor,
};

/// Intel N100 profile — `qsv*` encoders, NV12, kilobits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct N100;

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
            input_formats: &["NV12"],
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
            input_formats: &["NV12"],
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
            max_framerate: 60,
            bitrate_range: BitrateRange {
                min: 500,
                max: 20_000,
                unit: BitrateUnit::KilobitsPerSecond,
            },
        }
    }
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor] {
        N100_SOURCE_KINDS
    }
}
