//! NVIDIA Jetson profile — `nvv4l2*` encoders, NVMM memory, bits/second.

use crate::capture_normalization::CaptureNormalization;
use crate::preview_capability::PreviewEncoderSpec;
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
        super::encoder(self.hardware(), Codec::H265)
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
