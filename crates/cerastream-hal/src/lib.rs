//! cerastream-hal — hardware abstraction layer.
//!
//! Exposes [`PlatformProfile`], the per-platform encode profile, and selects
//! the right one for a device via a `match` over [`HardwareKind`] parsed from
//! the device setup-identity string. Four platforms are supported: [`Jetson`],
//! [`Rk3588`], [`N100`], and [`Generic`].
//!
//! Encoder elements, bitrate-property semantics (`venc_bps` vs `venc_kbps`),
//! convert chains, source caps, and capability flags are sourced from the
//! ceracoder `PipelineBuilder` builders and verified against the 126 golden
//! pipeline fixtures under `tests/fixtures/pipelines/`.
//!
//! GUARDRAIL: static layers chosen by one `match`; no runtime registration, no
//! dynamic plugin loading, no capability negotiation (`docs/ARCHITECTURE.md` §8).

mod capture_normalization;
mod decoder_selection;
pub mod platform;
mod preview_capability;
mod profiles;
mod source_kinds;
mod types;

pub use capture_normalization::{CaptureInputMemory, CaptureNormalization, CaptureOutput};
pub use decoder_selection::{
    preference_hint, select_decoder, DecoderClass, DecoderCodec, DecoderSelectionError,
    DecoderSpec, DetectedDecoder,
};
pub use preview_capability::{
    HeaderEmission, KeyframeIntervalUnit, PreviewBitrateProperty, PreviewCapsContract,
    PreviewDimensionSource, PreviewEncoderSpec, PreviewFramerateHandling, PreviewKeyframeContract,
};
pub use profiles::{
    preview_encoder_for, profile, profile_for, resolve_preview_encoder, Generic, Jetson, Rk3588,
    N100,
};
pub use source_kinds::id_to_input_kind;
pub use types::{
    BitrateProperty, BitrateUnit, Capabilities, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    Resolution, UnknownPlatform, VideoSourceDescriptor,
};

/// Build string combining the HAL version with its core dependency.
#[must_use]
pub fn version() -> String {
    format!(
        "hal {} (core {})",
        env!("CARGO_PKG_VERSION"),
        cerastream_core::version()
    )
}

#[cfg(test)]
#[path = "../../../tests/calver.rs"]
mod calver;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_reports_core() {
        let release = env!("CARGO_PKG_VERSION");
        assert!(calver::is_release_calver(release), "{release}");
        assert_eq!(version(), format!("hal {release} (core {release})"));
    }
}
