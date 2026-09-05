//! Rockchip RK3588 profile — `mpp*` encoders, in-encoder scaling, bits/second.

use super::{MPP_BPS, MPP_PREVIEW_BPS};
use crate::capture_normalization::{CaptureInputMemory, CaptureNormalization, CaptureOutput};
use crate::preview_capability::{
    HeaderEmission, KeyframeIntervalUnit, PreviewCapsContract, PreviewDimensionSource,
    PreviewEncoderSpec, PreviewFramerateHandling, PreviewKeyframeContract,
};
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
            bitrate: MPP_BPS,
            static_properties: &[
                ("zero-copy-pkt", "0"),
                ("qp-max", "51"),
                ("gop", "120"),
                ("width", "1920"),
                ("height", "1080"),
            ],
            input_formats: &["NV12"],
        }
    }
    fn h264_encoder(&self) -> EncoderSpec {
        EncoderSpec {
            element: "mpph264enc",
            codec: Codec::H264,
            bitrate: MPP_BPS,
            static_properties: &[("zero-copy-pkt", "0"), ("qp-max", "51"), ("gop", "120")],
            input_formats: &["NV12"],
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
    fn capture_normalization(&self) -> CaptureNormalization {
        CaptureNormalization::Rga {
            element: "rgaconvert",
            input_memory: CaptureInputMemory::DmaBuf,
            output: CaptureOutput::Nv12DmaBuf,
        }
    }
    fn capture_normalization_fallback(&self) -> Option<CaptureNormalization> {
        Some(CaptureNormalization::RK3588_RGA2)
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
        RK3588_SOURCE_KINDS
    }
    /// RK3588 is the one board today whose VEPU has a session to spare for the
    /// preview branch, so it is the one profile that declares a capability.
    ///
    /// `rc-mode=cbr` is stated here, never inherited: the production H.264
    /// template pins it explicitly (#112) because the plugin default belongs to
    /// `gstreamer1.0-rockchip1`, a package the image pipeline bumps on its own
    /// schedule. `zero-copy-pkt=0` matches the program descriptors — the preview
    /// appsink pulls the encoded buffer rather than reading it in place.
    ///
    /// Dimensions come off the sink caps, not the `width`/`height` properties the
    /// program path uses for in-encoder scaling: the preview branch downscales
    /// through the silicon `rgaconvert` path before the capsfilter.
    fn preview_encoder(&self) -> Option<PreviewEncoderSpec> {
        Some(PreviewEncoderSpec {
            element: "mpph264enc",
            codec: Codec::H264,
            bitrate: MPP_PREVIEW_BPS,
            keyframe: PreviewKeyframeContract {
                interval_property: "gop",
                interval_unit: KeyframeIntervalUnit::Frames,
                headers: HeaderEmission::ParserRepeatsHeaders,
            },
            caps: PreviewCapsContract {
                input_format: "NV12",
                dimensions: PreviewDimensionSource::SinkCaps,
                framerate: PreviewFramerateHandling::InheritUpstream,
                dimension_alignment: 2,
            },
            static_properties: &[("rc-mode", "cbr"), ("zero-copy-pkt", "0")],
        })
    }
}
