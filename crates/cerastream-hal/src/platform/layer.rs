use super::{Decl, Slot};
use crate::Codec;

/// Platform-specific behavior independent of provider selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    AllocationRouter,
    MppFormatTap,
    SnpsHdmirx,
}

/// One immutable level of the platform policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layer {
    pub id: &'static str,
    pub decls: &'static [(Slot, Decl)],
    pub quirks: &'static [Quirk],
    pub default_codec: Option<Codec>,
}
