use crate::BitrateProperty;

/// An element's static contract; no element is instantiated during resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementDecl {
    pub factory: &'static str,
    pub static_props: &'static [(&'static str, &'static str)],
    pub bitrate: Option<BitrateProperty>,
    pub input_formats: &'static [&'static str],
    pub needs_scaler: bool,
}

/// A selected element, ordered declarations, detection hint, or autoplug policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Element(ElementDecl),
    Ladder(&'static [ElementDecl]),
    Detected { hint: &'static [&'static str] },
    Autoplug,
}

/// An explicit provider or refusal. An absent slot inherits from later layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decl {
    Provide(Provider),
    Forbid(&'static str),
}
