use super::super::{Decl, ElementDecl, Layer, Provider, Slot};
use crate::profiles::VENC_KBPS;
use crate::{Codec, DecoderCodec};

/// Portable declarations, mirroring the current Generic profile.
pub static LAYER: Layer = Layer {
    id: "generic",
    decls: &[
        (
            Slot::Decode(DecoderCodec::H264),
            Decl::Provide(Provider::Detected {
                hint: &["avdec_h264", "openh264dec"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::H265),
            Decl::Provide(Provider::Detected {
                hint: &["avdec_h265"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::Mjpeg),
            Decl::Provide(Provider::Detected { hint: &["jpegdec"] }),
        ),
        (
            Slot::Normalize,
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "videoconvert",
                static_props: &[],
                bitrate: None,
                input_formats: &[],
                needs_scaler: true,
            })),
        ),
        (
            Slot::Encode(Codec::H264),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "x264enc",
                static_props: &[("speed-preset", "2"), ("key-int-max", "60")],
                bitrate: Some(VENC_KBPS),
                input_formats: &["I420"],
                needs_scaler: false,
            })),
        ),
        (
            Slot::Encode(Codec::H265),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "x265enc",
                static_props: &[("speed-preset", "2"), ("key-int-max", "60")],
                bitrate: Some(VENC_KBPS),
                input_formats: &["I420"],
                needs_scaler: false,
            })),
        ),
        (Slot::NetworkDecode, Decl::Provide(Provider::Autoplug)),
    ],
    quirks: &[],
    default_codec: Some(Codec::H264),
};
