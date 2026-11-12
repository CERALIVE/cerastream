use super::super::{Decl, ElementDecl, Layer, Provider, Slot};
use crate::profiles::VENC_BPS;
use crate::{Codec, DecoderCodec};

/// NVIDIA declarations currently used by the Jetson profile.
pub static LAYER: Layer = Layer {
    id: "nvidia_nvmm",
    decls: &[
        (
            Slot::Decode(DecoderCodec::H264),
            Decl::Provide(Provider::Detected {
                hint: &["nvv4l2decoder", "avdec_h264"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::H265),
            Decl::Provide(Provider::Detected {
                hint: &["nvv4l2decoder", "avdec_h265"],
            }),
        ),
        (
            Slot::Encode(Codec::H264),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "nvv4l2h264enc",
                static_props: &[
                    ("control-rate", "1"),
                    ("maxperf-enable", "true"),
                    ("insert-sps-pps", "true"),
                ],
                bitrate: Some(VENC_BPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
        (
            Slot::Encode(Codec::H265),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "nvv4l2h265enc",
                static_props: &[
                    ("control-rate", "1"),
                    ("qp-range", "28,50:0,36:0,50"),
                    ("iframeinterval", "60"),
                    ("preset-level", "4"),
                    ("maxperf-enable", "true"),
                    ("EnableTwopassCBR", "true"),
                    ("insert-sps-pps", "true"),
                ],
                bitrate: Some(VENC_BPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
    ],
    quirks: &[],
    default_codec: None,
};
