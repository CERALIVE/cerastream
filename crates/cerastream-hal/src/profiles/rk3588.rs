//! Rockchip RK3588 profile — `mpp*` encoders, in-encoder scaling, bits/second.

use super::VENC_BPS;
use crate::source_kinds::RK3588_SOURCE_KINDS;
use crate::types::{
    BitrateRange, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, VideoSourceDescriptor,
};

/// Rockchip RK3588 profile — `mpp*` encoders, in-encoder scaling, bits/second.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rk3588;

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
            bitrate_range: BitrateRange {
                min: 500_000,
                max: 20_000_000,
                unit: BitrateUnit::BitsPerSecond,
            },
        }
    }
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor] {
        RK3588_SOURCE_KINDS
    }
}
