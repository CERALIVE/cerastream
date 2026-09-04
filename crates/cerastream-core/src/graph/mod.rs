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
pub mod device_selection;
pub mod error;
pub mod normalization;
pub mod registry;
pub mod render;
pub mod signature;
pub mod silicon;
pub mod spec;
pub(crate) mod templates;

#[cfg(feature = "gst")]
pub mod properties;
#[cfg(feature = "gst")]
pub mod realize;

pub use builder::{
    audio_backend_available, build, build_capture_leg, build_passthrough,
    build_probed_with_audio_backend, build_with_audio_backend,
};
pub use config_mapping::{
    framerate_from_wire, framerate_to_wire, resolution_from_wire, resolution_to_wire, ParamsInvalid,
};
pub use device_selection::{
    device_defaults, resolve_audio_device, resolve_converter_factory, resolve_video_device,
    DeviceDefaults, DeviceRole, DeviceSelectionError, ProbedConverter, ProbedDevice,
};
pub use error::GraphError;
#[cfg(feature = "gst")]
pub use error::PropertyRejection;
pub use normalization::LegNormalization;
pub use registry::RoleRegistry;
pub use render::render_launch_string;
pub use signature::{GraphSignature, SigEdge, SigNode};
#[cfg(feature = "gst")]
pub use silicon::Rk3588PipelineAudit;
pub use silicon::{audit_rk3588_factory, audit_rk3588_graph, RK3588_PIXEL_FACTORIES};
pub use spec::{
    video_encoder_factory, AudioCodec, ElementSpec, EncodeSpec, Framerate, GraphSpec, Link,
    Overrides, PlatformProfile, Resolution, Role, SourceKind, VideoCodec,
};

#[cfg(feature = "gst")]
pub use properties::{apply_properties, preflight_element};
#[cfg(feature = "gst")]
pub use realize::{DelayHandle, EncoderHandle, OverlayHandle, ProgramSinkHandle, RealizedGraph};
