//! Core HAL types: the [`PlatformProfile`] trait, the [`HardwareKind`] selector
//! parsed from the device setup-identity string, the encoder/bitrate
//! descriptors, the capability flags, and the typed [`UnknownPlatform`] error.
//!
//! These are pure data declarations — no GStreamer element is ever
//! instantiated here. Selection is a `match` over [`HardwareKind`]; there is no
//! registry and no dynamic plugin loading (`docs/ARCHITECTURE.md` §8).

use core::fmt;

use crate::capture_normalization::CaptureNormalization;
use crate::preview_capability::PreviewEncoderSpec;

/// The four hardware platforms cerastream targets.
///
/// This is a closed set on purpose. A setup-identity string is parsed into one
/// of these variants and matched to a [`PlatformProfile`]; an unrecognised
/// string is a typed [`UnknownPlatform`] error, never a silent fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HardwareKind {
    /// NVIDIA Jetson (Tegra) — `nvv4l2*` hardware encoders, NVMM memory.
    Jetson,
    /// Rockchip RK3588 — `mpp*` hardware encoders, in-encoder scaling.
    Rk3588,
    /// Intel N100 (and family) — `qsv*` / VA-API hardware encoders.
    N100,
    /// Software fallback — `x26x` encoders, no hardware acceleration.
    Generic,
}

/// Unit the encoder's runtime bitrate property expects.
///
/// ceracoder discovers the encoder element by name and infers the unit from it:
/// a `venc_bps`-named element takes bits/second, a `venc_kbps`-named element
/// takes kilobits/second. See `ceracoder/src/gst/encoder_control.c` — it sets
/// `bitrate / bitrate_div` with `bitrate_div = 1` for `venc_bps` and `1000` for
/// `venc_kbps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateUnit {
    /// Bits per second (Jetson `nvv4l2*`, RK3588 `mpp*` → `venc_bps`).
    BitsPerSecond,
    /// Kilobits per second (N100 `qsv*`, generic `x26x` → `venc_kbps`).
    KilobitsPerSecond,
}

/// Per-platform bitrate range (min/max) in the platform's native unit.
///
/// The unit is determined by the platform's encoder bitrate property
/// (`BitrateUnit`). Jetson and RK3588 use bits/second; N100 and Generic use
/// kilobits/second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateRange {
    /// Minimum bitrate (in the platform's unit).
    pub min: u32,
    /// Maximum bitrate (in the platform's unit).
    pub max: u32,
    /// Unit the min/max values are expressed in.
    pub unit: BitrateUnit,
}

/// Codec a given encoder element produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// H.265 / HEVC.
    H265,
    /// H.264 / AVC.
    H264,
}

/// How cerastream/ceracoder addresses the encoder's dynamic-bitrate property.
///
/// TWO distinct names live here, deliberately kept apart — conflating them is the
/// exact bug this type guards against:
///
/// - `element_name` is the GStreamer `name=` **instance** handle the graph
///   builder assigns (`venc_bps` / `venc_kbps`) and the 20 ms bitrate loop looks
///   the encoder up by; it also doubles as the unit signal (`venc_bps` vs
///   `venc_kbps`). It is NOT a GObject property name.
/// - `gobject_property` is the real element **property** the bitrate loop
///   `set_property`s each tick. The first-party RK3588 `mpp*` encoders expose
///   `bitrate` in bits/second, while software/QSV encoders use the same property
///   name in kilobits/second. Writing the wrong name refuses stream startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateProperty {
    /// GStreamer `name=` instance handle — `venc_bps` or `venc_kbps`. The
    /// bitrate-loop lookup key + unit signal; NOT the GObject property name.
    pub element_name: &'static str,
    /// The real GObject property the runtime bitrate write targets. Distinct
    /// from `element_name` (see the type doc); this is what `set_property`
    /// receives.
    pub gobject_property: &'static str,
    /// Unit the property value is interpreted in.
    pub unit: BitrateUnit,
}

/// A concrete encoder element plus the static properties that characterise this
/// platform's encode path.
///
/// `static_properties` values trace to the golden pipeline fixtures under
/// `tests/fixtures/pipelines/<platform>/` (see the per-platform expectation
/// tests for the exact fixture each value comes from).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSpec {
    /// GStreamer encoder factory name, e.g. `nvv4l2h265enc`.
    pub element: &'static str,
    /// Codec produced by this element.
    pub codec: Codec,
    /// Runtime dynamic-bitrate handle + unit.
    pub bitrate: BitrateProperty,
    /// Characteristic static `(property, value)` pairs set on the element.
    pub static_properties: &'static [(&'static str, &'static str)],
    /// Raw pixel formats accepted at the encoder boundary after platform
    /// normalization.
    pub input_formats: &'static [&'static str],
}

impl EncoderSpec {
    /// Whether a static `(name, value)` property pair is present.
    #[must_use]
    pub fn has_property(&self, name: &str, value: &str) -> bool {
        self.static_properties
            .iter()
            .any(|&(n, v)| n == name && v == value)
    }
}

/// Pixel dimensions (used for `max_resolution`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Resolution {
    /// 1920×1080.
    pub const HD_1080P: Self = Self {
        width: 1920,
        height: 1080,
    };
    /// 3840×2160.
    pub const UHD_4K: Self = Self {
        width: 3840,
        height: 2160,
    };
}

/// Static capability flags for a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Whether an H.265 encode path exists.
    pub supports_h265: bool,
    /// Whether encoding is hardware-accelerated (`false` ⇒ software `x26x`).
    pub hardware_accelerated: bool,
    /// Highest resolution the platform's golden fixtures exercise.
    pub max_resolution: Resolution,
    /// Highest whole-frame rate represented by the engine's encode presets.
    pub max_framerate: u32,
    /// Per-platform bitrate range (min/max in the platform's native unit).
    pub bitrate_range: BitrateRange,
}

/// One video source a platform can ingest, in the **VideoSource-id string
/// space** CeraUI persists (`camlink`, `libuvch264`, `hdmi`, `usb_mjpeg`,
/// `v4l_mjpeg`, `rtmp`, `srt`, `test`) — never a raw `InputKind`. These
/// descriptors are the engine-owned source of truth that lets CeraUI drop its
/// per-board `pipeline-sources.ts` tables; the fields mirror that file's
/// `SourceMeta` one-for-one.
///
/// `decklink` is deliberately absent from every board: there is no engine build
/// path for it (`crate::id_to_input_kind` returns `None`), so the N100 list
/// drops it relative to the legacy table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSourceDescriptor {
    /// VideoSource id, e.g. `usb_mjpeg` — matches CeraUI's persisted `pipeline`.
    pub id: &'static str,
    /// Whether the source can carry an audio leg.
    pub supports_audio: bool,
    /// Whether a resolution override is honoured for this source.
    pub supports_resolution_override: bool,
    /// Whether a framerate override is honoured for this source.
    pub supports_framerate_override: bool,
    /// Default capture resolution label (e.g. `1080p`).
    pub default_resolution: &'static str,
    /// Default capture framerate in whole fps (e.g. `30`).
    pub default_framerate: u32,
}

/// Error returned when a setup-identity string names no known platform.
///
/// Deliberately distinct from any "fall back to generic" behaviour: an
/// unrecognised platform is a typed error, never a silent default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPlatform {
    /// The identity string that failed to parse.
    pub identity: String,
}

impl fmt::Display for UnknownPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown hardware platform: {:?}", self.identity)
    }
}

impl std::error::Error for UnknownPlatform {}

impl HardwareKind {
    /// Parse a device setup-identity string into a [`HardwareKind`].
    ///
    /// Accepts the canonical tokens `jetson`, `rk3588`, `n100`, `generic`
    /// (case-insensitive, surrounding whitespace ignored). Any other string
    /// yields [`UnknownPlatform`] — never a silent generic fallback.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownPlatform`] carrying the original identity string when it
    /// matches none of the four known platforms.
    pub fn from_identity(identity: &str) -> Result<Self, UnknownPlatform> {
        match identity.trim().to_ascii_lowercase().as_str() {
            "jetson" => Ok(Self::Jetson),
            "rk3588" => Ok(Self::Rk3588),
            "n100" => Ok(Self::N100),
            "generic" => Ok(Self::Generic),
            _ => Err(UnknownPlatform {
                identity: identity.to_string(),
            }),
        }
    }

    /// The canonical lowercase token for this platform — the exact inverse of
    /// [`HardwareKind::from_identity`], so `from_identity(k.as_str()) == Ok(k)`
    /// for every variant. This is the single source of truth for the wire
    /// vocabulary shared with the IPC `platform.hardware_kind` field and CeraUI's
    /// `setup.hw` string space.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jetson => "jetson",
            Self::Rk3588 => "rk3588",
            Self::N100 => "n100",
            Self::Generic => "generic",
        }
    }
}

impl core::str::FromStr for HardwareKind {
    type Err = UnknownPlatform;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_identity(s)
    }
}

/// A hardware platform's encode profile.
///
/// Implemented by the four zero-sized platform structs in
/// the private `crate::profiles` module. The trait is object-safe so selection can return
/// `Box<dyn PlatformProfile>` from a single `match` site.
pub trait PlatformProfile {
    /// Which platform this profile is for.
    fn hardware(&self) -> HardwareKind;

    /// The H.265 encoder element + its static properties.
    fn h265_encoder(&self) -> EncoderSpec;

    /// The H.264 encoder element + its static properties.
    fn h264_encoder(&self) -> EncoderSpec;

    /// The platform's default encode path — the encoder the golden fixtures
    /// predominantly use. Hardware platforms default to H.265; the software
    /// `Generic` profile overrides this to H.264 (`x264enc`).
    fn default_encoder(&self) -> EncoderSpec {
        self.h265_encoder()
    }

    /// Video convert/scale element chain feeding the encoder input.
    fn convert_chain(&self) -> &'static [&'static str];

    /// Preferred source caps (memory space / pixel format) at the encoder input.
    fn source_caps_preference(&self) -> &'static str;

    /// How this platform's capture legs are reconciled to the switch-shared
    /// caps: which converter, on which memory path, to which pixel format.
    ///
    /// Defaults to [`CaptureNormalization::SOFTWARE_I420`] so a newly added
    /// platform never claims a hardware converter it has not run. Granting one
    /// is a change to THIS descriptor and nothing else — `cerastream-core`
    /// consumes it as opaque element/property data and never names a board.
    fn capture_normalization(&self) -> CaptureNormalization {
        CaptureNormalization::SOFTWARE_I420
    }

    /// A silicon-backed compatibility path tried only when the preferred
    /// normalization cannot activate. Software conversion is never an implicit
    /// fallback for a hardware profile.
    fn capture_normalization_fallback(&self) -> Option<CaptureNormalization> {
        None
    }

    /// Static capability flags.
    fn capabilities(&self) -> Capabilities;

    /// Per-platform bitrate range (min/max in the platform's native unit).
    fn bitrate_range(&self) -> BitrateRange {
        self.capabilities().bitrate_range
    }

    /// The video sources this platform can ingest, in VideoSource-id string
    /// space — parity with CeraUI's retired `pipeline-sources.ts` per-board
    /// tables. `decklink` is intentionally excluded (no engine build path).
    fn supported_source_kinds(&self) -> &'static [VideoSourceDescriptor];

    /// The platform's hardware preview encoder plus its complete property
    /// contract, or `None` when the board has no second encode session to spare
    /// and the preview branch stays on software `x264enc`. `None` is the default
    /// so a newly added platform never claims a hardware preview it has not run;
    /// granting one is a change to THIS descriptor and nothing else.
    fn preview_encoder(&self) -> Option<PreviewEncoderSpec> {
        None
    }
}
