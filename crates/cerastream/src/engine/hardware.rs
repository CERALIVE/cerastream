//! Hardware/platform detection and codec resolution, extracted from the engine
//! facade (E5, no behavior change). `resolve_hardware_kind` picks the platform
//! from injected probes; the profile/codec helpers stay pure.

use cerastream_core::config::Config;
use cerastream_core::graph::{PlatformProfile, SourceKind, VideoCodec};
use cerastream_hal::platform::{board_from_compatible, BoardId};
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::VideoCodec as WireVideoCodec;

/// Injectable hardware-detection inputs (Todo 38).
///
/// [`HardwareProbes::real`] reads `/proc/device-tree/compatible`,
/// `/proc/device-tree/model`, and `/sys/class/dmi/id/product_name` fail-safe (any
/// read failure yields `None`); tests supply fixture closures so
/// [`resolve_hardware_kind`] is exercised without touching the host filesystem.
pub struct HardwareProbes {
    /// `/proc/device-tree/compatible` contents (the SoC `compatible` string list,
    /// NUL-separated), or `None`. This is the RELIABLE SoC marker — it always
    /// carries `rockchip,rk3588` on an RK3588 board even when `model` omits it.
    pub device_tree_compatible: Box<dyn Fn() -> Option<String>>,
    /// `/proc/device-tree/model` contents (NUL/whitespace-trimmed), or `None`.
    pub device_tree_model: Box<dyn Fn() -> Option<String>>,
    /// `/sys/class/dmi/id/product_name` contents (trimmed), or `None`.
    pub dmi_product_name: Box<dyn Fn() -> Option<String>>,
}

impl HardwareProbes {
    /// Production probes reading the real device-tree + DMI paths, failing safe to
    /// `None` on any read error (absent file, permission, non-UTF-8).
    #[must_use]
    pub fn real() -> Self {
        Self {
            device_tree_compatible: Box::new(|| read_probe_file("/proc/device-tree/compatible")),
            device_tree_model: Box::new(|| read_probe_file("/proc/device-tree/model")),
            dmi_product_name: Box::new(|| read_probe_file("/sys/class/dmi/id/product_name")),
        }
    }
}

/// Resolve only exact board-compatible tokens; chip detection stays separate.
#[must_use]
pub fn resolve_board(probes: &HardwareProbes) -> Option<BoardId> {
    (probes.device_tree_compatible)()
        .as_deref()
        .and_then(board_from_compatible)
}

/// Read a hardware-identity sysfs/procfs file, trimming the trailing NUL that
/// device-tree property strings carry plus surrounding whitespace. Any error maps
/// to `None` so a missing/unreadable path never propagates.
pub(crate) fn read_probe_file(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim_end_matches('\0').trim().to_string())
}

/// Resolve the engine's hardware platform (Todo 38): an explicit `[platform]
/// hardware` config key wins; otherwise auto-detect from the injected probes.
///
/// NEVER panics and NEVER selects a non-generic profile on an unknown/unreadable
/// host — [`HardwareKind::Generic`] is the floor (mirrors CeraUI's `isRealDevice`
/// fail-safe contract in `apps/backend/src/modules/system/device-detection.ts`).
#[must_use]
pub fn resolve_hardware_kind(cfg: &Config, probes: &HardwareProbes) -> HardwareKind {
    if let Some(token) = cfg.platform.hardware.as_deref() {
        return HardwareKind::from_identity(token).unwrap_or(HardwareKind::Generic);
    }
    detect_hardware_kind(probes)
}

/// Auto-detect the platform from device-tree / DMI markers, failing safe to
/// [`HardwareKind::Generic`] on an unreadable or unrecognised host.
///
/// `compatible` is checked BEFORE `model` because it is the reliable SoC marker:
/// boards like the Radxa ROCK 5B+ report `model` = "Radxa ROCK 5B+" (no SoC token)
/// while `compatible` still carries `rockchip,rk3588`. `model` remains a
/// belt-and-suspenders fallback for boards that name the SoC in the model string.
/// Mirrors CeraUI `isRealDevice()`'s compatible-first rule.
pub(crate) fn detect_hardware_kind(probes: &HardwareProbes) -> HardwareKind {
    for probe in [&probes.device_tree_compatible, &probes.device_tree_model] {
        if let Some(id) = probe() {
            let id = id.to_ascii_lowercase();
            if id.contains("rockchip") || id.contains("rk3588") {
                return HardwareKind::Rk3588;
            }
            if id.contains("jetson") || id.contains("tegra") {
                return HardwareKind::Jetson;
            }
        }
    }
    if let Some(product) = (probes.dmi_product_name)() {
        if product.to_ascii_lowercase().contains("n100") {
            return HardwareKind::N100;
        }
    }
    HardwareKind::Generic
}

/// Build the startup warning emitted when a `[platform].hardware` override is
/// active, naming BOTH the configured override token and what auto-detection
/// would otherwise have selected — so a silently-forced profile is visible in the
/// journal. Returns `None` when no override is set (detection is authoritative and
/// there is nothing to warn about). Pure so the message contract is unit-tested
/// without capturing stderr.
#[must_use]
pub fn hardware_override_warning(cfg: &Config, probes: &HardwareProbes) -> Option<String> {
    let override_token = cfg.platform.hardware.as_deref()?;
    let detected = detect_hardware_kind(probes).as_str();
    Some(format!(
        "warning: [platform].hardware override active: forcing '{override_token}' \
         (auto-detection would select '{detected}')"
    ))
}

/// GStreamer name of the video `fallbackswitch` the encode tail is spliced onto,
/// so `build_session` can recover it from the realized pipeline (the graph module
/// exposes no switch role handle — switching stays engine-owned).
pub(crate) const VIDEO_SWITCH_NAME: &str = "video_switch";

/// Legacy `start.pipeline` aliases the engine has always realized as the
/// test-pattern program, kept working verbatim for existing callers.
pub(crate) const TEST_PATTERN_ALIASES: [&str; 4] =
    ["", "test", "test_pattern", "generic_test_pattern"];

/// VideoSource ids this engine ADVERTISES whose spelling differs from the
/// canonical [`SourceKind::as_str`] form.
///
/// `capabilities_impl` puts `VideoSourceDescriptor::id` (the `cerastream-hal`
/// tables) straight on the wire and CeraUI echoes it back verbatim as
/// `start.pipeline` — so without these three rows the engine rejects its own
/// advertised vocabulary. `test` needs no row; [`TEST_PATTERN_ALIASES`] has it.
///
/// Additive — canonical spellings keep resolving. Completeness against the HAL is
/// pinned by `every_advertised_source_id_is_accepted_by_start`.
pub(crate) const HAL_SOURCE_ID_ALIASES: [(&str, SourceKind); 3] = [
    ("libuvch264", SourceKind::LibuvcH264),
    ("rtmp", SourceKind::RtmpLocalhost),
    ("srt", SourceKind::SrtPort4000),
];

pub(crate) const ALL_SOURCE_KINDS: [SourceKind; 11] = [
    SourceKind::Camlink,
    SourceKind::Hdmi,
    SourceKind::V4lMjpeg,
    SourceKind::UsbMjpeg,
    SourceKind::LibuvcH264,
    SourceKind::UvcH265,
    SourceKind::RtmpLocalhost,
    SourceKind::SrtPort4000,
    SourceKind::TestPattern,
    SourceKind::Decklink,
    SourceKind::AudioOnly,
];

pub(crate) fn platform_profile(platform: HardwareKind) -> PlatformProfile {
    match platform {
        HardwareKind::Generic => PlatformProfile::Generic,
        HardwareKind::Jetson => PlatformProfile::Jetson,
        HardwareKind::N100 => PlatformProfile::N100,
        HardwareKind::Rk3588 => PlatformProfile::Rk3588,
    }
}

/// The platform's default egress codec when `start.codec` is absent: H.264 on the
/// software `Generic` floor, H.265 on the hardware profiles — the same policy as
/// the HAL `default_encoder()` (Generic overrides to H.264, hardware defaults to
/// H.265).
pub(crate) fn default_video_codec(profile: PlatformProfile) -> VideoCodec {
    match profile {
        PlatformProfile::Generic => VideoCodec::H264,
        _ => VideoCodec::H265,
    }
}

/// Resolve the graph video codec for a `start` request: an explicit wire codec
/// maps 1:1 (`h264`/`h265`), an absent codec falls to the platform default.
pub(crate) fn resolve_video_codec(
    wire: Option<WireVideoCodec>,
    profile: PlatformProfile,
) -> Result<VideoCodec, EngineError> {
    match wire {
        Some(WireVideoCodec::H264) => Ok(VideoCodec::H264),
        Some(WireVideoCodec::H265) => Ok(VideoCodec::H265),
        Some(WireVideoCodec::Av1) => Err(EngineError::ParamsInvalid(format!(
            "codec-unsupported: codec 'av1' is not available on platform '{}'",
            profile.as_str()
        ))),
        None => Ok(default_video_codec(profile)),
    }
}

/// Reverse-map a wire `pipeline` id onto a [`SourceKind`]. The legacy
/// test-pattern aliases plus the canonical `test_pattern` resolve to
/// [`SourceKind::TestPattern`]; the advertised HAL spellings resolve through
/// [`HAL_SOURCE_ID_ALIASES`]; any other id is matched against
/// [`SourceKind::as_str`]. An id matching none is a typed reject — never a silent
/// test-pattern fallback for a garbage id.
pub(crate) fn source_kind_from_pipeline(pipeline: &str) -> Result<SourceKind, EngineError> {
    if TEST_PATTERN_ALIASES.contains(&pipeline) {
        return Ok(SourceKind::TestPattern);
    }
    if let Some((_, kind)) = HAL_SOURCE_ID_ALIASES.iter().find(|(id, _)| *id == pipeline) {
        return Ok(*kind);
    }
    ALL_SOURCE_KINDS
        .into_iter()
        .find(|kind| kind.as_str() == pipeline)
        .ok_or_else(|| EngineError::ParamsInvalid(format!("unknown pipeline id '{pipeline}'")))
}
