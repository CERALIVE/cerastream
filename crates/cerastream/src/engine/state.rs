//! Pure passthrough-decision FSM extracted from `engine.rs` (no behavior
//! change). Re-exported by the parent so every call site keeps its path.

use super::{DiscoveredDevice, InputKind, Overrides, Resolution, VideoCodec, VideoPassthrough};

/// Whether a session builds a same-codec passthrough graph or today's transcode
/// graph. A `Passthrough` session stores no encoder, starts no bitrate thread, has
/// no fallbackswitch, and reports `active_encode.passthrough = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    Transcode,
    Composition,
    Passthrough,
}

impl SessionMode {
    pub(crate) const fn transcode(composition: bool) -> Self {
        if composition {
            Self::Composition
        } else {
            Self::Transcode
        }
    }
}

/// A static (pre-probe) passthrough ineligibility reason. Each maps to a
/// machine-stable token the `force` typed start failure names, and the `auto` path
/// logs before resolving to transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassthroughIneligible {
    /// The source is not a compressed UVC capture (raw / MJPEG / network / test).
    NotCompressed,
    /// The capture codec differs from the requested output codec (layer A could
    /// not match — the device does not offer the output codec).
    CrossCodec,
    /// The bitrate overlay is on, so a `textoverlay` must be composited (needs decode).
    OverlayEnabled,
    /// A forced scale/rate change (requested caps ⊄ the device's advertised caps).
    CapsChange,
    /// The MEASURED keyframe cadence exceeds 2 s (`gop-too-long`).
    GopTooLong,
    /// The GOP preflight could not be run/observed (`gop-unknown`).
    GopUnknown,
}

impl PassthroughIneligible {
    /// The machine-stable reason token CeraUI switches on.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            PassthroughIneligible::NotCompressed => "not-compressed",
            PassthroughIneligible::CrossCodec => "cross-codec",
            PassthroughIneligible::OverlayEnabled => "overlay-enabled",
            PassthroughIneligible::CapsChange => "caps-change",
            PassthroughIneligible::GopTooLong => "gop-too-long",
            PassthroughIneligible::GopUnknown => "gop-unknown",
        }
    }
}

/// The outcome of the bounded GOP preflight probe. `duration_ms` is the wall-clock
/// the probe spent observing the capture, recorded in `active_encode.gop_probe_ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum GopProbe {
    /// Observed keyframe interval ≤ 2 s with in-band parameter sets — passthrough OK.
    /// `mode` is the width, height and frame rate the capture's caps carried.
    Eligible {
        duration_ms: u64,
        mode: Option<(u32, u32, f64)>,
    },
    /// Observed keyframe interval > 2 s (`gop-too-long`).
    Ineligible { duration_ms: u64 },
    /// Could not observe a cadence (build/timeout/error) — `gop-unknown`, fail-closed.
    Unknown { duration_ms: u64 },
}

/// The resolved passthrough decision (layer C). Either build a passthrough graph
/// for the compressed capture `kind`, or build today's transcode graph — carrying
/// the GOP-probe telemetry (`active_encode.gop_probe_outcome` / `gop_probe_ms`) and
/// a human `log_reason` the engine prints. A `force`-ineligible case is NOT here —
/// it is an `Err(PassthroughIneligible)` from [`decide_passthrough`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PassthroughDecision {
    Passthrough {
        kind: InputKind,
        gop_probe_ms: u64,
        mode: Option<(u32, u32, f64)>,
    },
    Transcode {
        gop_probe_outcome: &'static str,
        gop_probe_ms: Option<u64>,
        log_reason: &'static str,
    },
}

/// Resolve the passthrough decision from the mode × adaptive × static-eligibility ×
/// GOP-probe matrix (layer C). PURE: the caller injects `static_result` (the static
/// gates) and a `probe` closure (run only when a probe could change the outcome), so
/// the whole matrix is unit-testable without hardware.
///
/// - `off` ⇒ transcode, probe NOT run.
/// - `auto`: static-ineligible ⇒ transcode (logged); adaptive active ⇒ transcode
///   (probe NOT run); else probe — eligible ⇒ passthrough, ineligible/unknown ⇒
///   transcode (logged with the GOP outcome).
/// - `force`: static-ineligible ⇒ `Err(reason)` (typed start failure); else probe —
///   eligible ⇒ passthrough, ineligible ⇒ `Err(GopTooLong)`, unknown ⇒
///   `Err(GopUnknown)`. `force` NEVER silently transcodes.
pub(crate) fn decide_passthrough(
    mode: VideoPassthrough,
    adaptive_active: bool,
    static_result: Result<InputKind, PassthroughIneligible>,
    probe: impl FnOnce() -> GopProbe,
) -> Result<PassthroughDecision, PassthroughIneligible> {
    let transcode = |outcome: &'static str, ms: Option<u64>, why: &'static str| {
        Ok(PassthroughDecision::Transcode {
            gop_probe_outcome: outcome,
            gop_probe_ms: ms,
            log_reason: why,
        })
    };
    match mode {
        VideoPassthrough::Off => transcode("skipped", None, "passthrough-off"),
        VideoPassthrough::Auto => match static_result {
            Err(reason) => transcode("skipped", None, reason.reason()),
            Ok(_) if adaptive_active => transcode("skipped", None, "adaptive-active"),
            Ok(kind) => match probe() {
                GopProbe::Eligible { duration_ms, mode } => Ok(PassthroughDecision::Passthrough {
                    kind,
                    gop_probe_ms: duration_ms,
                    mode,
                }),
                GopProbe::Ineligible { duration_ms } => {
                    transcode("ineligible", Some(duration_ms), "gop-too-long")
                }
                GopProbe::Unknown { duration_ms } => {
                    transcode("unknown", Some(duration_ms), "gop-unknown")
                }
            },
        },
        VideoPassthrough::Force => {
            let kind = static_result?;
            match probe() {
                GopProbe::Eligible { duration_ms, mode } => Ok(PassthroughDecision::Passthrough {
                    kind,
                    gop_probe_ms: duration_ms,
                    mode,
                }),
                GopProbe::Ineligible { .. } => Err(PassthroughIneligible::GopTooLong),
                GopProbe::Unknown { .. } => Err(PassthroughIneligible::GopUnknown),
            }
        }
    }
}

/// The GStreamer media type a compressed capture `kind` delivers pre-decode, used
/// for the same-codec and caps-subset passthrough gates.
fn passthrough_media_type(kind: &InputKind) -> Option<&'static str> {
    match kind {
        InputKind::UvcH264 { .. } => Some(VideoCodec::H264.info().media_type),
        InputKind::UvcH265 { .. } => Some(VideoCodec::H265.info().media_type),
        _ => None,
    }
}

/// Whether the device can produce the requested (resolution, framerate) NATIVELY
/// for `media_type` — the "requested caps ⊆ device caps" gate. A `None` override is
/// unconstrained (native, no forced scale/rate change). When an override is set but
/// the device advertises no matching per-mode cap entry, the requested caps are NOT
/// a subset ⇒ ineligible (fail-closed toward transcode).
fn device_offers_requested_caps(
    device: &DiscoveredDevice,
    media_type: &str,
    overrides: &Overrides,
) -> bool {
    let want_res = overrides.resolution.map(Resolution::dims);
    let want_fps = overrides.framerate.map(|f| f.fraction());
    if want_res.is_none() && want_fps.is_none() {
        return true;
    }
    device.caps_entries.iter().any(|e| {
        e.media_type == media_type
            && want_res.is_none_or(|(w, h)| e.width == Some(w) && e.height == Some(h))
            && want_fps.is_none_or(|f| e.framerates.iter().any(|fr| fr == f))
    })
}

/// The static (pre-probe) passthrough gates for a resolved capture (layer C). Every
/// gate must hold for a probe to follow: a compressed UVC `kind`, same codec as the
/// output, overlay disabled, and requested caps ⊆ the device's advertised caps.
/// Returns the compressed `kind` on success, or the first failed gate's reason.
pub(crate) fn static_passthrough_eligibility(
    kind: Option<&InputKind>,
    device: Option<&DiscoveredDevice>,
    video: VideoCodec,
    overlay: bool,
    overrides: &Overrides,
) -> Result<InputKind, PassthroughIneligible> {
    let kind = kind.ok_or(PassthroughIneligible::NotCompressed)?;
    let media_type = passthrough_media_type(kind).ok_or(PassthroughIneligible::NotCompressed)?;
    let same_codec = match kind {
        InputKind::UvcH264 { .. } => matches!(video, VideoCodec::H264 | VideoCodec::X264),
        InputKind::UvcH265 { .. } => video == VideoCodec::H265,
        _ => false,
    };
    if !same_codec {
        return Err(PassthroughIneligible::CrossCodec);
    }
    if overlay {
        return Err(PassthroughIneligible::OverlayEnabled);
    }
    match device {
        Some(dev) if !device_offers_requested_caps(dev, media_type, overrides) => {
            Err(PassthroughIneligible::CapsChange)
        }
        None if overrides.resolution.is_some() || overrides.framerate.is_some() => {
            Err(PassthroughIneligible::CapsChange)
        }
        _ => Ok(kind.clone()),
    }
}
