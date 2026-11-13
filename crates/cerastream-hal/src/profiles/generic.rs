//! Software H.264 profile — no hardware accel, kbit/second.

use crate::capture_normalization::CaptureNormalization;
use crate::preview_capability::PreviewEncoderSpec;
use crate::source_kinds::GENERIC_SOURCE_KINDS;
use crate::types::{
    BitrateRange, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, VideoSourceDescriptor,
};

// Kept for the trait; H.265 is not offered on Generic.
const H265_ENCODER: EncoderSpec = EncoderSpec {
    element: "x265enc",
    codec: Codec::H265,
    bitrate: super::VENC_KBPS,
    static_properties: &[("speed-preset", "2"), ("key-int-max", "60")],
    input_formats: &["I420"],
};

/// Software H.264 profile — no hardware accel, kbit/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Generic;

impl PlatformProfile for Generic {
    fn hardware(&self) -> HardwareKind {
        HardwareKind::Generic
    }
    fn h265_encoder(&self) -> EncoderSpec {
        H265_ENCODER
    }
    fn h264_encoder(&self) -> EncoderSpec {
        super::encoder(self.hardware(), Codec::H264)
    }
    fn default_encoder(&self) -> EncoderSpec {
        super::default_encoder(self.hardware())
    }
    fn capture_normalization(&self) -> CaptureNormalization {
        super::software_capture_normalization(self.hardware())
    }
    fn preview_encoder(&self) -> Option<PreviewEncoderSpec> {
        super::preview_encoder(self.hardware(), "videoscale")
    }
    fn convert_chain(&self) -> &'static [&'static str] {
        &["videoconvert"]
    }
    fn source_caps_preference(&self) -> &'static str {
        "video/x-raw"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_h265: false,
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
