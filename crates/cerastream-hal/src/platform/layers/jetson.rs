use super::super::Layer;
use crate::Codec;

/// Jetson currently inherits providers from its accelerator and general layers.
pub static LAYER: Layer = Layer {
    id: "jetson",
    decls: &[],
    quirks: &[],
    default_codec: Some(Codec::H265),
};
