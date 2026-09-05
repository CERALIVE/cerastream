//! Software fallback profile — `x26x` encoders, no hardware accel, kbit/second.

use super::VENC_KBPS;
use crate::source_kinds::GENERIC_SOURCE_KINDS;
use crate::types::{
    BitrateRange, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, VideoSourceDescriptor,
};

/// Software fallback profile — `x26x` encoders, no hardware accel, kbit/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Generic;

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
            input_formats: &["I420"],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "x264enc",
            codec: Codec::H264,
            bitrate: VENC_KBPS,
            static_properties: &[("speed-preset", "2"), ("key-int-max", "60")],
            input_formats: &["I420"],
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
            max_framerate: 60,
            bitrate_range: BitrateRange {
                min: 500,
                max: 15_000,
                unit: BitrateUnit::KilobitsPerSecond,
            },
        }
    }
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor] {
        GENERIC_SOURCE_KINDS
    }
}
