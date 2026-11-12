use super::super::Layer;
use crate::Codec;

/// N100 currently inherits all providers from its accelerator and general layers.
pub static LAYER: Layer = Layer {
    id: "n100",
    decls: &[],
    quirks: &[],
    default_codec: Some(Codec::H265),
};
