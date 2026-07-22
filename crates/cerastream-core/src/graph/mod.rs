//! Programmatic pipeline-graph construction.
//!
//! Given `(PlatformProfile, SourceKind, EncodeSpec, Overrides)` the
//! [`builder::build`] function produces a typed [`spec::GraphSpec`] — an ordered
//! element list with properties and explicit links — which:
//!   * is realized into a live `gst::Pipeline` element-by-element (no
//!     `gst_parse_launch`) by [`realize::RealizedGraph`] (the `gst` feature), and
//!   * has a normalized [`signature::GraphSignature`] checked for equivalence
//!     against the 126 read-only golden fixtures (the `golden_fixtures` test).
//!
//! Load-bearing elements are reached by [`spec::Role`] through the
//! [`registry::RoleRegistry`] and the realized typed handles — never by the
//! ceracoder magic element names.

pub mod builder;
pub mod config_mapping;
pub mod error;
pub mod registry;
pub mod signature;
pub mod spec;
pub(crate) mod templates;

#[cfg(feature = "gst")]
pub mod realize;

pub use builder::{build, build_capture_leg, build_passthrough};
pub use config_mapping::{
    framerate_from_wire, framerate_to_wire, resolution_from_wire, resolution_to_wire, ParamsInvalid,
};
pub use error::GraphError;
pub use registry::RoleRegistry;
pub use signature::{GraphSignature, SigEdge, SigNode};
pub use spec::{
    video_encoder_factory, AudioCodec, ElementSpec, EncodeSpec, Framerate, GraphSpec, Link,
    Overrides, PlatformProfile, Resolution, Role, SourceKind, VideoCodec,
};

#[cfg(feature = "gst")]
pub use realize::{DelayHandle, EncoderHandle, OverlayHandle, ProgramSinkHandle, RealizedGraph};
