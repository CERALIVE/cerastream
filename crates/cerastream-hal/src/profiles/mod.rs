//! The concrete [`PlatformProfile`] implementations — one file per platform —
//! and the `match`-based selector.
//!
//! GUARDRAIL: selection is trait objects + `match` ONLY. No registry, no
//! dynamic plugin loading, no capability-negotiation protocol
//! (`docs/ARCHITECTURE.md` §8).
//!
//! Per-platform data is sourced from the ceracoder `PipelineBuilder` builders
//! (retired 2026-06-11; preserved at github.com/CERALIVE/ceracoder) and verified
//! against the golden fixtures under `tests/fixtures/pipelines/`. Each encoder's
//! representative static properties are the 1080p variant's values (see the
//! fixture cited in the per-platform expectation tests).
//!
//! ADDING A PLATFORM: one new file + one `match` arm + one identity-parse arm —
//! the full runbook with validation steps is `docs/adding-a-platform.md`.

mod generic;
mod jetson;
mod n100;
mod rk3588;

pub use generic::Generic;
pub use jetson::Jetson;
pub use n100::N100;
pub use rk3588::Rk3588;

use crate::capture_normalization::{CaptureInputMemory, CaptureNormalization, CaptureOutput};
use crate::platform::{chain_for, resolve, ElementDecl, Provider, Resolution, Slot};
use crate::preview_capability::{
    HeaderEmission, KeyframeIntervalUnit, PreviewBitrateProperty, PreviewCapsContract,
    PreviewDimensionSource, PreviewEncoderSpec, PreviewFramerateHandling, PreviewKeyframeContract,
};
use crate::types::{
    BitrateProperty, BitrateUnit, Codec, EncoderSpec, HardwareKind, PlatformProfile,
    UnknownPlatform,
};

/// Bitrate property for encoder elements that expose runtime rate control through
/// the GObject `bitrate` property in bits/second. The `gobject_property` field
/// names the property exposed by the encoder plugin; it is independent of the
/// `venc_bps` element-instance name used by the bitrate-loop lookup.
pub(crate) const VENC_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    gobject_property: "bitrate",
    unit: BitrateUnit::BitsPerSecond,
};

/// RK3588 `mpp*` bitrate property: the GObject `bitrate` in bits/second on the
/// `venc_bps`-named element. The first-party `mpph264enc`/`mpph265enc` plugin
/// also exposes `bitrate-min`/`bitrate-max`. The element *instance* name remains
/// `venc_bps`, which is the bitrate-loop lookup key and unit signal.
pub(crate) const MPP_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    gobject_property: "bitrate",
    unit: BitrateUnit::BitsPerSecond,
};

/// Software/QSV-encoder bitrate property: the GObject `bitrate` (in
/// kilobits/second) on the `venc_kbps`-named element. `x264enc`/`x265enc` and
/// `qsvh264enc`/`qsvh265enc` all expose `bitrate` in kbit/s (GStreamer plugin
/// docs: qsv `"bitrate" … Target bitrate in kbit/sec`; x264enc likewise).
pub(crate) const VENC_KBPS: BitrateProperty = BitrateProperty {
    element_name: "venc_kbps",
    gobject_property: "bitrate",
    unit: BitrateUnit::KilobitsPerSecond,
};

/// Build the [`PlatformProfile`] for a known [`HardwareKind`].
///
/// This is the sole selection site — a `match`, never a registry (guardrail:
/// trait objects + `match` only).
#[must_use]
pub fn profile(kind: HardwareKind) -> Box<dyn PlatformProfile> {
    match kind {
        HardwareKind::Jetson => Box::new(Jetson),
        HardwareKind::Rk3588 => Box::new(Rk3588),
        HardwareKind::N100 => Box::new(N100),
        HardwareKind::Generic => Box::new(Generic),
    }
}

/// Parse a device setup-identity string and return its platform profile.
///
/// # Errors
///
/// Returns [`UnknownPlatform`] when the identity matches none of the known
/// platforms — no panic, no silent generic fallback.
pub fn profile_for(identity: &str) -> Result<Box<dyn PlatformProfile>, UnknownPlatform> {
    HardwareKind::from_identity(identity).map(profile)
}

/// Resolve a profile's hardware preview-encoder capability, or `None` when the
/// board declares none and the preview branch stays on software `x264enc`.
///
/// THE hardware-preview selection site. Generic preview/config/IPC modules never
/// name a platform; they ask here and take whatever the profile declares, which
/// is what makes enabling hardware preview on a board a profile-descriptor-only
/// change. `tests/preview_selection_layout.rs` enforces that boundary against the
/// source, `tests/preview_encoder_boundary.rs` against the behaviour.
#[must_use]
pub fn resolve_preview_encoder(profile: &dyn PlatformProfile) -> Option<PreviewEncoderSpec> {
    profile.preview_encoder()
}

/// [`resolve_preview_encoder`] for a [`HardwareKind`] — the form the engine
/// calls, holding a platform it resolved once at startup.
#[must_use]
pub fn preview_encoder_for(kind: HardwareKind) -> Option<PreviewEncoderSpec> {
    resolve_preview_encoder(profile(kind).as_ref())
}

fn element(kind: HardwareKind, slot: Slot) -> Option<&'static ElementDecl> {
    match resolve(chain_for(kind, None), slot) {
        Resolution::Selected {
            provider: Provider::Element(decl),
            ..
        } => Some(decl),
        Resolution::Selected {
            provider: Provider::Ladder(_) | Provider::Detected { .. } | Provider::Autoplug,
            ..
        }
        | Resolution::Unsupported { .. } => None,
    }
}

#[expect(
    clippy::expect_used,
    reason = "Every built-in Encode slot declares an element with a bitrate property"
)]
fn encoder(kind: HardwareKind, codec: Codec) -> EncoderSpec {
    let decl = element(kind, Slot::Encode(codec)).expect("built-in encoder declaration");
    EncoderSpec {
        element: decl.factory,
        codec,
        bitrate: decl.bitrate.expect("encoder bitrate declaration"),
        static_properties: decl.static_props,
        input_formats: decl.input_formats,
    }
}

#[expect(
    clippy::expect_used,
    reason = "Every built-in chain declares its default codec"
)]
fn default_encoder(kind: HardwareKind) -> EncoderSpec {
    let chain = chain_for(kind, None);
    let codec = chain
        .specific
        .iter()
        .chain(chain.general)
        .find_map(|layer| layer.default_codec)
        .expect("built-in default codec declaration");
    encoder(kind, codec)
}

#[expect(
    clippy::expect_used,
    reason = "Every built-in Normalize slot declares an element"
)]
fn normalization_element(kind: HardwareKind) -> &'static str {
    element(kind, Slot::Normalize)
        .expect("built-in normalization declaration")
        .factory
}

fn software_capture_normalization(kind: HardwareKind) -> CaptureNormalization {
    CaptureNormalization::Software {
        element: normalization_element(kind),
        input_memory: CaptureInputMemory::SystemMemory,
        output: CaptureOutput::I420SystemMemory,
    }
}

#[expect(
    clippy::expect_used,
    reason = "The declared preview encoder has a bitrate property and an input format"
)]
fn preview_encoder(kind: HardwareKind, scaler: &'static str) -> Option<PreviewEncoderSpec> {
    let decl = element(kind, Slot::PreviewEncode)?;
    let bitrate = decl.bitrate.expect("preview bitrate declaration");
    Some(PreviewEncoderSpec {
        element: decl.factory,
        scaler,
        codec: Codec::H264,
        bitrate: PreviewBitrateProperty {
            property: bitrate.gobject_property,
            unit: bitrate.unit,
            scale_divisor: 1,
        },
        keyframe: PreviewKeyframeContract {
            interval_property: "gop",
            interval_unit: KeyframeIntervalUnit::Frames,
            headers: HeaderEmission::ParserRepeatsHeaders,
        },
        caps: PreviewCapsContract {
            input_format: decl.input_formats.first().expect("preview input format"),
            dimensions: PreviewDimensionSource::SinkCaps,
            framerate: PreviewFramerateHandling::InheritUpstream,
            dimension_alignment: 2,
        },
        static_properties: decl.static_props,
    })
}

#[cfg(test)]
mod encoder_lockstep {
    use super::*;
    use cerastream_core::graph::{
        video_encoder_factory, PlatformProfile as CoreProfile, VideoCodec,
    };

    fn core_platform(kind: HardwareKind) -> CoreProfile {
        match kind {
            HardwareKind::Generic => CoreProfile::Generic,
            HardwareKind::Jetson => CoreProfile::Jetson,
            HardwareKind::N100 => CoreProfile::N100,
            HardwareKind::Rk3588 => CoreProfile::Rk3588,
        }
    }

    /// Every HAL `PlatformProfile::h264_encoder` element MUST equal the
    /// `cerastream-core::graph::video_encoder_factory(platform, H264)` result.
    /// A drift here means the graph builder would place a different encoder
    /// element than the one HAL declares canonical — a silent regression the
    /// golden fixture corpus cannot catch (no `mpph264enc`/`qsvh264enc`/
    /// `nvv4l2h264enc` fixtures exist).
    #[test]
    fn h264_encoder_element_matches_core_video_encoder_factory() {
        for kind in [
            HardwareKind::Generic,
            HardwareKind::Jetson,
            HardwareKind::N100,
            HardwareKind::Rk3588,
        ] {
            let hal_element = profile(kind).h264_encoder().element;
            let core_element = video_encoder_factory(core_platform(kind), VideoCodec::H264)
                .unwrap_or_else(|| panic!("{kind:?}: core surface must define an H.264 encoder"));
            assert_eq!(
                hal_element, core_element,
                "{kind:?} H.264 encoder drift: HAL `{hal_element}` vs core `{core_element}`"
            );
        }
    }

    /// The same lockstep for H.265: HAL's `h265_encoder().element` equals the
    /// core surface's `video_encoder_factory(_, H265)` on every hardware
    /// platform. Generic + H265 is deliberately typed-unsupported in core (no
    /// golden fixture pins `x265enc`), and this test asserts the mismatch is
    /// intentional — HAL still lists `x265enc` for symmetry.
    #[test]
    fn h265_encoder_element_matches_core_video_encoder_factory() {
        for kind in [
            HardwareKind::Jetson,
            HardwareKind::N100,
            HardwareKind::Rk3588,
        ] {
            let hal_element = profile(kind).h265_encoder().element;
            let core_element = video_encoder_factory(core_platform(kind), VideoCodec::H265)
                .unwrap_or_else(|| panic!("{kind:?}: core surface must define an H.265 encoder"));
            assert_eq!(
                hal_element, core_element,
                "{kind:?} H.265 encoder drift: HAL `{hal_element}` vs core `{core_element}`"
            );
        }
        // Generic is the deliberate mismatch — HAL says `x265enc` for symmetry,
        // core says `None` because no golden fixture pins it.
        assert_eq!(
            profile(HardwareKind::Generic).h265_encoder().element,
            "x265enc"
        );
        assert_eq!(
            video_encoder_factory(CoreProfile::Generic, VideoCodec::H265),
            None,
            "Generic + H265 must stay typed-unsupported in core (no fixture pins x265enc)"
        );
    }
}
