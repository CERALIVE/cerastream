//! Capture-source RESOLUTION: which concrete ingest [`InputKind`] one discovered
//! device is driven with, under a capture intent, an output codec, and — since
//! Todo 18 — an explicit capture-MODE family.
//!
//! Split out of `engine::capture` (which keeps leg ASSEMBLY: spec building,
//! realization into the pipeline, and the pre-flight probe) when the mode contract
//! pushed that file past its pure-LOC ceiling. Every name here is re-exported from
//! `engine::capture`, so existing `super::capture::…` paths are unchanged.
//!
//! The resolution has three layers, applied in order:
//!
//!   1. **Mode** (Todo 18) — an explicit `start.input_mode` names the family
//!      outright. This is the ONLY way to reach the non-precedence family of a
//!      dual-format camera: a DJI Osmo carries H.264 and MJPEG on one node, and
//!      precedence always picks H.264, so its MJPEG ladder is otherwise dead.
//!   2. **Intent** — a format-specific `pipeline` id (`usb_mjpeg`, `libuvch264`)
//!      names the family for the SELECTED device.
//!   3. **Precedence** — `Auto` resolves from the probed caps, preferring the
//!      least USB bandwidth: H.265 → H.264 → MJPEG → raw.

use cerastream_core::graph::{Overrides, SourceKind, VideoCodec};
use cerastream_core::sources::resolve_uvc_selector;
use cerastream_core::sources::{
    stable_identity, DiscoveredDevice, InputKind, SRT_INGEST_DEFAULT_PORT,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{CaptureDeviceKind, StartParams};

use super::super::devices::{capture_family_from_caps, CaptureFamily};
use super::CaptureIntent;

/// The `/sys` a camera's USB facts are read from: the live mount, unless a test
/// that owns its whole process points it at a synthetic tree.
pub(crate) fn sysfs_root() -> std::path::PathBuf {
    #[cfg(test)]
    {
        let root = SYSFS_ROOT.lock().clone();
        if let Some(root) = root {
            return root;
        }
    }
    std::path::PathBuf::from(cerastream_core::sources::node_loss::SYSFS_ROOT)
}

#[cfg(test)]
pub(crate) static SYSFS_ROOT: parking_lot::Mutex<Option<std::path::PathBuf>> =
    parking_lot::Mutex::new(None);

/// Resolve the concrete ingest [`InputKind`] for one discovered device under a
/// capture intent (layer A codec-matched): an explicit format-specific intent wins
/// over the probed caps; an `Auto` intent resolves the family from the caps. For a
/// dual-codec `libuvch264src` device the resolved codec PREFERS the one matching
/// the requested output `video` codec so a same-codec path (passthrough or
/// same-codec transcode) is possible instead of a needless cross-codec transcode.
pub(crate) fn resolve_input_kind(
    intent: CaptureIntent,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    resolve_input_kind_in_mode(intent, device, overrides, video, None)
}

/// [`resolve_input_kind`] with an explicit capture-MODE family (Todo 18).
///
/// `mode` is the operator's `start.input_mode` pick, already mapped to a
/// [`CaptureFamily`]. When present it OVERRIDES the precedence resolution that
/// would otherwise classify a dual-format camera — it is the only way to reach the
/// MJPEG ladder of a device that also offers H.264, because precedence always
/// prefers the compressed UVC family. When absent, behaviour is byte-identical to
/// the pre-0.11.0 path.
///
/// A mode the device does not advertise is a typed reject, never a silent fallback
/// to the default family: an operator who asked for MJPEG and got H.264 would be
/// streaming a mode they did not choose, with no way to tell.
pub(crate) fn resolve_input_kind_in_mode(
    intent: CaptureIntent,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
    mode: Option<CaptureFamily>,
) -> Result<InputKind, EngineError> {
    let bound = super::orientation::bound(overrides, device).map(|p| p.media);
    // A cleared binding. `intent` and `mode` can still be another camera's here.
    if bound == Some(None) && intent != CaptureIntent::TestPattern {
        return auto_input_kind(device, overrides, video);
    }
    let bound = bound.flatten().map(|media| match media {
        "video/x-h264" => CaptureFamily::UvcH264,
        "video/x-h265" => CaptureFamily::UvcH265,
        _ => CaptureFamily::Mjpeg,
    });
    // The one place that every open, check and preview asks, so none can take another one's format.
    let (intent, mode) = match intent {
        _ if !is_for_another(overrides, device) => (intent, mode),
        CaptureIntent::Explicit(_) => (CaptureIntent::Auto, None),
        CaptureIntent::Auto | CaptureIntent::TestPattern => (intent, None),
    };
    if let Some(family) = bound.or(mode) {
        if matches!(intent, CaptureIntent::TestPattern) {
            return Err(EngineError::ParamsInvalid(
                "test-pattern intent has no discoverable capture device".to_string(),
            ));
        }
        return mode_input_kind(family, device, overrides);
    }
    match intent {
        CaptureIntent::TestPattern => Err(EngineError::ParamsInvalid(
            "test-pattern intent has no discoverable capture device".to_string(),
        )),
        CaptureIntent::Auto => auto_input_kind(device, overrides, video),
        CaptureIntent::Explicit(source) => explicit_input_kind(source, device, overrides, video),
    }
}

/// Whether the format that is set was chosen for another camera than `device`, which then opens in its
/// own best one. A number does not tell: the next camera that is plugged in can get it.
pub(crate) fn is_for_another(overrides: &Overrides, device: &DiscoveredDevice) -> bool {
    let owner = overrides.format_owner.as_ref();
    owner.is_some_and(|owner| stable_identity(device).as_ref() != Some(owner))
}

/// The camera that `params` choose their format for. `None` if they name none.
pub(crate) fn format_owner(params: &StartParams, cameras: &[DiscoveredDevice]) -> Option<String> {
    let named = params.input_id.as_ref()?;
    stable_identity(cameras.iter().find(|camera| &camera.id == named)?)
}

/// Map the wire `start.input_mode` onto the capture family it selects.
///
/// Absent ⇒ `None` (precedence resolution, the pre-0.11.0 behaviour). A value that
/// names no SELECTABLE family — `hdmi`, `camlink`, `audio`, `test`, `network` —
/// is rejected here rather than ignored: those are device classifications, not
/// capture modes, and silently dropping the field would start the stream in a mode
/// the caller did not ask for.
pub(crate) fn requested_capture_mode(
    mode: Option<CaptureDeviceKind>,
) -> Result<Option<CaptureFamily>, EngineError> {
    let Some(kind) = mode else {
        return Ok(None);
    };
    super::super::devices::family_from_wire_kind(kind)
        .map(Some)
        .ok_or_else(|| {
            EngineError::ParamsInvalid(format!(
                "input_mode '{}' is not a selectable capture mode",
                kind.as_str()
            ))
        })
}

/// Realize ONE named capture family against a device, or reject it because the
/// device does not advertise that family's media type.
pub(crate) fn mode_input_kind(
    family: CaptureFamily,
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> Result<InputKind, EngineError> {
    let media_type = super::super::devices::family_media_type(family);
    if !device
        .caps_summary
        .media_types
        .iter()
        .any(|m| m == media_type)
    {
        return Err(EngineError::ParamsInvalid(format!(
            "input-format-unsupported: device '{}' does not offer format '{media_type}'",
            device.id
        )));
    }
    Ok(match family {
        CaptureFamily::UvcH265 => InputKind::UvcH265 {
            index: resolve_uvc_selector(&sysfs_root(), device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
        },
        CaptureFamily::UvcH264 => InputKind::UvcH264 {
            index: resolve_uvc_selector(&sysfs_root(), device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
            profile_high: false,
        },
        CaptureFamily::Mjpeg => InputKind::Mjpeg {
            device: device.path.clone(),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
        },
        CaptureFamily::Raw => raw_input_kind(device)?,
    })
}

/// Codec-matched capture selection for a dual-codec `libuvch264src` device (layer
/// A): prefer the device format matching the requested OUTPUT `video` codec when
/// the device advertises it, so a same-codec path is possible — output H.265 +
/// device offers H.265 ⇒ capture H.265; output H.264 + device offers H.264 ⇒
/// capture H.264. When the device advertises only ONE compressed codec, that one is
/// used (a genuine cross-codec transcode when it differs from the output). H.265 is
/// preferred as the fallback (least USB bandwidth), matching the auto policy.
pub(crate) fn libuvc_matched_kind(
    video: VideoCodec,
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> InputKind {
    let offers = |mt: &str| device.caps_summary.media_types.iter().any(|m| m == mt);
    let offers_h265 = offers("video/x-h265");
    let offers_h264 = offers("video/x-h264");
    let use_h265 = match video {
        VideoCodec::H265 => offers_h265,
        VideoCodec::X264 | VideoCodec::H264 => !offers_h264 && offers_h265,
    };
    if use_h265 {
        InputKind::UvcH265 {
            index: resolve_uvc_selector(&sysfs_root(), device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
        }
    } else {
        InputKind::UvcH264 {
            index: resolve_uvc_selector(&sysfs_root(), device),
            resolution: overrides.resolution,
            framerate: overrides.framerate,
            profile_high: false,
        }
    }
}

pub(crate) fn explicit_input_kind(
    source: SourceKind,
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match source {
        SourceKind::Hdmi => InputKind::HdmiV4l2 {
            device: path.unwrap_or_else(|| device.id.clone()),
        },
        SourceKind::Camlink => raw_input_kind(device)?,
        SourceKind::UsbMjpeg | SourceKind::V4lMjpeg => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        // The `libuvch264` source id is the dual-codec UVC camera: pick the capture
        // codec matching the output (layer A), never a fixed H.264.
        SourceKind::LibuvcH264 => libuvc_matched_kind(video, device, overrides),
        SourceKind::UvcH265 => InputKind::UvcH265 {
            index: resolve_uvc_selector(&sysfs_root(), device),
            resolution,
            framerate,
        },
        SourceKind::RtmpLocalhost => InputKind::RtmpLocalhost,
        SourceKind::SrtPort4000 => InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        },
        SourceKind::TestPattern | SourceKind::AudioOnly | SourceKind::Decklink => {
            return Err(EngineError::ParamsInvalid(format!(
                "pipeline '{}' is not a discoverable video capture family",
                source.as_str()
            )))
        }
    };
    Ok(kind)
}

fn raw_input_kind(device: &DiscoveredDevice) -> Result<InputKind, EngineError> {
    if super::super::devices::driver_is_hdmi_rx(device) {
        Ok(InputKind::HdmiV4l2 {
            device: device.path.clone().unwrap_or_else(|| device.id.clone()),
        })
    } else if super::super::devices::device_is_camlink(device)
        && device
            .caps_summary
            .media_types
            .iter()
            .any(|media| media == "video/x-raw")
    {
        Ok(InputKind::Camlink {
            device: device.path.clone(),
        })
    } else {
        Err(EngineError::ParamsInvalid(format!(
            "raw-capture-not-supported: device '{}' is present but has no supported raw capture path",
            device.id
        )))
    }
}

pub(crate) fn auto_input_kind(
    device: &DiscoveredDevice,
    overrides: &Overrides,
    video: VideoCodec,
) -> Result<InputKind, EngineError> {
    let path = device.path.clone();
    let resolution = overrides.resolution;
    let framerate = overrides.framerate;
    let kind = match capture_family_from_caps(&device.caps_summary) {
        // A compressed UVC family: codec-matched to the output (layer A).
        Some(CaptureFamily::UvcH265 | CaptureFamily::UvcH264) => {
            libuvc_matched_kind(video, device, overrides)
        }
        Some(CaptureFamily::Mjpeg) => InputKind::Mjpeg {
            device: path,
            resolution,
            framerate,
        },
        Some(CaptureFamily::Raw) => raw_input_kind(device)?,
        None => {
            return Err(EngineError::ParamsInvalid(format!(
                "device '{}' advertises no usable video capture format",
                device.id
            )))
        }
    };
    Ok(kind)
}

/// The [`InputKind`] the ACTIVE capture device resolves to, for seeding the
/// reported incoming codec at start.
///
/// The active device is the caller's selection when it is playable, else the first
/// playable one — a signal-less leg is never it, because the stream will not be
/// carrying that device's codec.
pub(crate) fn active_capture_kind(
    build: &super::CaptureLegBuild,
    devices: &[DiscoveredDevice],
    degraded: &[String],
) -> Option<InputKind> {
    let playable = |d: &&DiscoveredDevice| !degraded.iter().any(|x| x == &d.id);
    let device = build
        .selected
        .and_then(|id| devices.iter().find(|d| d.id == id))
        .filter(playable)
        .or_else(|| devices.iter().find(playable))?;
    let intent = super::capture_intent_for_device(build.intent, build.selected, device);
    resolve_input_kind_in_mode(
        intent,
        device,
        build.overrides,
        build.video,
        build.mode_for(device),
    )
    .ok()
}
