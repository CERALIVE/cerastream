use super::super::{Decl, ElementDecl, Layer, Provider, Slot};
use crate::profiles::VENC_KBPS;
use crate::{Codec, DecoderCodec};

/// Intel QSV declarations currently used by the N100 profile.
pub static LAYER: Layer = Layer {
    id: "intel_qsv",
    decls: &[
        (
            Slot::Decode(DecoderCodec::H264),
            Decl::Provide(Provider::Detected {
                hint: &["qsvh264dec", "vah264dec", "avdec_h264"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::H265),
            Decl::Provide(Provider::Detected {
                hint: &["qsvh265dec", "vah265dec", "avdec_h265"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::Mjpeg),
            Decl::Provide(Provider::Detected {
                hint: &["vajpegdec", "jpegdec"],
            }),
        ),
        (
            Slot::Encode(Codec::H264),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "qsvh264enc",
                static_props: &[
                    ("rate-control", "1"),
                    ("target-usage", "7"),
                    ("low-latency", "true"),
                ],
                bitrate: Some(VENC_KBPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
        (
            Slot::Encode(Codec::H265),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "qsvh265enc",
                static_props: &[
                    ("gop-size", "60"),
                    ("rate-control", "1"),
                    ("target-usage", "7"),
                    ("low-latency", "true"),
                ],
                bitrate: Some(VENC_KBPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
    ],
    quirks: &[],
    default_codec: None,
};
