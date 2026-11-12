use super::super::Layer;

// Nothing in today's provider data depends on the CPU architecture.
pub static LAYER: Layer = Layer {
    id: "amd64",
    decls: &[],
    quirks: &[],
    default_codec: None,
};
