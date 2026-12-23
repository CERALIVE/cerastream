use super::super::{Decl, ElementDecl, Layer, Provider, Quirk, Slot};
use crate::profiles::MPP_BPS;
use crate::{BitrateProperty, BitrateUnit, Codec};

/// RK3588's program and preview encode declarations.
pub static LAYER: Layer = Layer {
    id: "rk3588",
    decls: &[
        (
            Slot::Encode(Codec::H264),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "mpph264enc",
                static_props: &[
                    ("zero-copy-pkt", "0"),
                    ("header-mode", "each-idr"),
                    ("qp-max", "51"),
                    ("gop", "120"),
                ],
                bitrate: Some(MPP_BPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
        (
            Slot::Encode(Codec::H265),
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "mpph265enc",
                static_props: &[
                    ("zero-copy-pkt", "0"),
                    ("header-mode", "each-idr"),
                    ("qp-max", "51"),
                    ("gop", "120"),
                    ("width", "1920"),
                    ("height", "1080"),
                ],
                bitrate: Some(MPP_BPS),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
        (
            Slot::PreviewEncode,
            Decl::Provide(Provider::Element(ElementDecl {
                factory: "mpph264enc",
                static_props: &[("rc-mode", "cbr"), ("zero-copy-pkt", "0")],
                bitrate: Some(BitrateProperty {
                    element_name: "preview_enc",
                    gobject_property: "bitrate",
                    unit: BitrateUnit::BitsPerSecond,
                }),
                input_formats: &["NV12"],
                needs_scaler: false,
            })),
        ),
    ],
    quirks: &[Quirk::SnpsHdmirx],
    default_codec: Some(Codec::H265),
};
