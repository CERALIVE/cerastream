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
