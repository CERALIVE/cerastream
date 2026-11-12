use super::super::{Decl, ElementDecl, Layer, Provider, Quirk, Slot};
use crate::DecoderCodec;

/// Required Rockchip decode, normalization, composition and network providers.
pub static LAYER: Layer = Layer {
    id: "rockchip_mpp",
    decls: &[
        (
            Slot::Decode(DecoderCodec::H264),
            Decl::Provide(Provider::Detected {
                hint: &["mppvideodec"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::H265),
            Decl::Provide(Provider::Detected {
                hint: &["mppvideodec"],
            }),
        ),
        (
            Slot::Decode(DecoderCodec::Mjpeg),
            Decl::Provide(Provider::Detected {
                hint: &["mppjpegdec"],
            }),
        ),
        (
            Slot::Normalize,
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "rgaconvert",
                static_props: &[],
                bitrate: None,
                input_formats: &[],
                needs_scaler: false,
            })),
        ),
        (
            Slot::Compose,
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "rgacompositor",
                static_props: &[],
                bitrate: None,
                input_formats: &[],
                needs_scaler: false,
            })),
        ),
        (
            Slot::NetworkDecode,
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "tsdemux",
                static_props: &[],
                bitrate: None,
                input_formats: &[],
                needs_scaler: false,
            })),
        ),
    ],
    quirks: &[Quirk::AllocationRouter, Quirk::MppFormatTap],
    default_codec: None,
};
