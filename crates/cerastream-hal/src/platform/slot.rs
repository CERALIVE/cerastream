use crate::{Codec, DecoderCodec};

/// One picture capability selected independently from the layer chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Decode(DecoderCodec),
    Normalize,
    Compose,
    Encode(Codec),
    PreviewEncode,
    NetworkDecode,
}
