use super::spec::{PlatformProfile, SourceKind};

/// Why a graph could not be built or realized.
#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    #[error("platform '{}' does not support source '{}'", platform.as_str(), kind.as_str())]
    UnsupportedSource {
        platform: PlatformProfile,
        kind: SourceKind,
    },

    #[error("unsupported combination: {0}")]
    Unsupported(String),

    #[error(transparent)]
    DeviceSelection(#[from] super::device_selection::DeviceSelectionError),

    #[cfg(feature = "gst")]
    #[error("gstreamer element factory '{0}' is not installed")]
    MissingElement(String),

    #[cfg(feature = "gst")]
    #[error("failed to build element '{factory}': {source}")]
    ElementBuild {
        factory: String,
        #[source]
        source: gstreamer::glib::BoolError,
    },

    #[cfg(feature = "gst")]
    #[error("failed to link {from} -> {to}: {source}")]
    Link {
        from: String,
        to: String,
        #[source]
        source: gstreamer::glib::BoolError,
    },

    #[cfg(feature = "gst")]
    #[error("element '{factory}' rejected property '{property}': {rejection}")]
    Property {
        factory: String,
        property: String,
        rejection: PropertyRejection,
    },

    #[cfg(feature = "gst")]
    #[error("invalid caps '{caps}': {source}")]
    Caps {
        caps: String,
        #[source]
        source: gstreamer::glib::BoolError,
    },

    #[cfg(feature = "gst")]
    #[error("link references element index {index} but the graph has only {len} element(s)")]
    InvalidLinkIndex { index: usize, len: usize },
}

/// Why a GStreamer element factory refused a property an [`super::spec::ElementSpec`]
/// declared. Both halves are silent failures without a check: an unknown name is a
/// no-op write (rate control that never engages), and an unparseable value panics
/// inside `set_property_from_str`.
#[cfg(feature = "gst")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyRejection {
    /// The element class exposes no property of that name.
    Unknown,
    /// The property exists, but the declared value does not parse into its type.
    Unparseable,
}

#[cfg(feature = "gst")]
impl std::fmt::Display for PropertyRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PropertyRejection::Unknown => "no such property on the element class",
            PropertyRejection::Unparseable => "value does not parse into the property's type",
        })
    }
}
