use super::spec::{PlatformProfile, SourceKind};
use crate::config::AudioBackend;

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

    #[error("software-pixel-path-rejected: RK3588 graph contains factory '{factory}'")]
    SoftwarePixelPathRejected { factory: String },

    #[error(
        "audio.backend='{backend}' requires GStreamer element factory '{factory}', but it is not installed"
    )]
    AudioBackendUnavailable {
        backend: AudioBackend,
        factory: &'static str,
    },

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
    #[error("gstreamer element '{factory}' failed its READY-state preflight")]
    ElementPreflight { factory: String },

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

    /// A realized pipeline was built but could not be brought to PLAYING inside
    /// its bound — the device it needs is busy, absent, or refused it. Distinct
    /// from every variant above, all of which fail before the pipeline runs.
    #[cfg(feature = "gst")]
    #[error("pipeline did not reach PLAYING within its bound: {0}")]
    NotPlaying(String),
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
    /// The property has no G_PARAM_WRITABLE flag.
    ReadOnly,
    /// G_PARAM_CONSTRUCT_ONLY forbids writes after object construction.
    ConstructOnly,
}

#[cfg(feature = "gst")]
impl std::fmt::Display for PropertyRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PropertyRejection::Unknown => "no such property on the element class",
            PropertyRejection::Unparseable => "value does not parse into the property's type",
            PropertyRejection::ReadOnly => "not writable (read-only)",
            PropertyRejection::ConstructOnly => {
                "construct-only (must be set during object construction)"
            }
        })
    }
}
