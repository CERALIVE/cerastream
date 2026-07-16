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

use crate::types::{BitrateProperty, BitrateUnit, HardwareKind, PlatformProfile, UnknownPlatform};

/// Jetson `nvv4l2*` bitrate property: the GObject `bitrate` (in bits/second) on
/// the `venc_bps`-named element. `gst-inspect-1.0 nvv4l2h264enc` /
/// `nvv4l2h265enc` list a `bitrate` property (`Default: 4000000`), and NVIDIA
/// document its unit as bits/second — unlike the kbit/s `x26x`/`qsv` encoders.
pub(crate) const VENC_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    gobject_property: "bitrate",
    unit: BitrateUnit::BitsPerSecond,
};

/// RK3588 `mpp*` bitrate property: the GObject `bps` (in bits/second) on the
/// `venc_bps`-named element. gst-rockchip's `mpph264enc`/`mpph265enc` expose
/// their rate control as `bps` (with `bps-min`/`bps-max`) — there is NO
/// `bitrate` property (verified on a Rock 5B+ via `gst-inspect-1.0 mpph264enc`;
/// corroborated by Joshua-Riek/ubuntu-rockchip#972, where `bitrate` raises
/// `g_object_set_is_valid_property`). Only the GObject property differs from
/// Jetson; the element *instance* name stays `venc_bps` (the bitrate-loop lookup
/// key + bits/second unit signal).
pub(crate) const MPP_BPS: BitrateProperty = BitrateProperty {
    element_name: "venc_bps",
    gobject_property: "bps",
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
