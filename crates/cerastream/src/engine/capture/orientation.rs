use super::{default_resolution::capture_default_resolution, source_mode::rate_value};
use crate::engine::{devices, hardware, output_size, preview_publish, session, Engine};
use cerastream_core::graph::{
    config_mapping::{framerate_from_wire, RESOLUTIONS},
    spec::CameraPreference,
    Framerate, Overrides, Resolution,
};
use cerastream_core::sources::{
    is_uvc_compressed, probe_deliverable_modes, stable_identity, CapsEntry, DeliverableModes,
    DiscoveredDevice, InputKind,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::messages::{
    CaptureDeviceKind, OrientationOwner, SourceOrientation, StartParams,
};
use cerastream_ipc::EngineError::{self, SourceOrientationUnavailable as Unavailable};

pub(crate) use cerastream_core::sources::spec::CameraMode as ExactMode;
mod running;

pub(crate) fn selected<'a>(
    params: &StartParams,
    cameras: &'a [DiscoveredDevice],
) -> Option<&'a DiscoveredDevice> {
    cameras
        .iter()
        .find(|d| params.input_id.as_ref().is_none_or(|id| id == &d.id))
}

pub(crate) fn apply_camera_delta(
    platform: HardwareKind,
    params: &mut StartParams,
    delta: &cerastream_ipc::messages::ChangeConfigParams,
    cameras: &[DiscoveredDevice],
    inherited_tier: Option<Resolution>,
) -> Result<(), EngineError> {
    let intent = super::capture_intent_from_pipeline(&params.pipeline)?;
    if super::network_leg(intent).is_some() || intent == super::CaptureIntent::TestPattern {
        if let (Some(None), Some(owner)) = (delta.input_mode, &mut params.orientation_owner) {
            owner.cleared = true;
            owner.opened = None;
            owner.running.clear();
        }
        return Ok(());
    }
    let Some(device) = selected(params, cameras) else {
        return Ok(());
    };
    // Keep the established orientation and tuple if only the program changes
    // and the camera cannot supply the new pair. A fresh pick remains strict.
    if delta.input_id.is_none()
        && delta.input_mode.is_none()
        && delta.pipeline.is_none()
        && delta.picture_shape != Some(cerastream_ipc::messages::PictureShape::MatchFeed)
        && (delta.resolution.is_some() || delta.framerate.is_some())
    {
        let mode = session::resolve_overrides(params)?;
        let media = params
            .orientation_owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .running
                    .iter()
                    .find(|c| owns(&c.id, &c.identity, device))
            })
            .and_then(|c| devices::family_from_wire_kind(c.family))
            .map(devices::family_media_type);
        let tier = mode.resolution.or(inherited_tier);
        if media.zip(tier).is_some_and(|(media, size)| {
            if in_force(params, device) == Some(SourceOrientation::Portrait) {
                return !offers_portrait(device, media, size, mode.framerate);
            }
            super::source_mode::lacks_mode(device, media, size, mode.framerate, false)
        }) {
            return Ok(());
        }
    }
    let Some(owner) = &mut params.orientation_owner else {
        return Ok(());
    };
    running::apply_delta(owner, delta, device);
    if !owns(&owner.id, &owner.identity, device) {
        if device.id == owner.id && delta.input_mode.is_none() {
            params.input_mode = None;
        }
        return Ok(());
    }
    owner.id.clone_from(&device.id);
    if delta.resolution.is_some() || delta.framerate.is_some() || delta.input_mode.is_some() {
        owner.opened = None;
    }
    if delta.resolution.is_some() {
        owner.resolution.clone_from(&delta.resolution);
    }
    if delta.framerate.is_some() {
        owner.framerate = delta.framerate;
    }
    match delta.input_mode {
        Some(Some(mode)) => (owner.family, owner.cleared) = (mode, false),
        Some(None) => owner.cleared = true,
        None => {}
    }
    if owner.cleared {
        // Open what a Start without a mode opens. The tuples this camera ran in
        // belong to the old family; without them the Start's direction applies.
        owner.running.retain(|c| !owns(&c.id, &c.identity, device));
        let family = camera_family(platform, params, device)?;
        params.orientation_owner =
            family
                .zip(params.orientation_owner.take())
                .map(|(family, owner)| OrientationOwner {
                    family,
                    cleared: false,
                    opened: None,
                    ..owner
                });
        if params.orientation_owner.is_none() {
            params.source_orientation = None;
        }
    }
    Ok(())
}

/// The tier is landscape. Only a rate listed on its portrait counterpart can
/// replace the running portrait tuple.
fn offers_portrait(
    device: &DiscoveredDevice,
    media: &str,
    tier: Resolution,
    rate: Option<Framerate>,
) -> bool {
    let (long, short) = tier.dims();
    let size = (short, long);
    let ceiling = rate.and_then(|fps| rate_value(fps.fraction()));
    let eligible = |listed| {
        let mode = ExactMode { size, rate: listed };
        within_ceiling(mode, ceiling) && framerate_from_wire(mode.fps()).ok() == rate
    };
    preview_publish::expanded_entries(device, false)
        .iter()
        .any(|entry| {
            entry.media_type == media
                && entry.width.zip(entry.height) == Some(size)
                && (rate.is_none()
                    || entry
                        .framerates
                        .iter()
                        .filter_map(|text| fraction(text))
                        .any(eligible))
        })
}

pub(crate) fn owns(id: &str, key: &Option<String>, device: &DiscoveredDevice) -> bool {
    *key == identity(device)
        && (id == device.id || device.serial.is_some() || device.hardware_serial.is_some())
}

/// The orientation `device` is opened in. It belongs to the camera it was chosen for, so
/// another one selected since has none.
pub(crate) fn in_force(
    params: &StartParams,
    device: &DiscoveredDevice,
) -> Option<SourceOrientation> {
    let owner = params.orientation_owner.as_ref()?;
    params
        .source_orientation
        .filter(|_| owns(&owner.id, &owner.identity, device))
}

pub(crate) fn remember(
    params: &mut StartParams,
    device: &DiscoveredDevice,
    mode: Option<ExactMode>,
) {
    if let (Some(owner), Some(m)) = (&mut params.orientation_owner, mode) {
        if owns(&owner.id, &owner.identity, device) {
            owner.opened = Some((m.size.0, m.size.1, m.rate.0, m.rate.1));
        }
    }
}

pub(crate) fn matches_output(mode: ExactMode, size: (u32, u32), rate: Framerate) -> bool {
    mode.size == size && Some(mode.fps()) == rate_value(rate.fraction())
}

pub(crate) fn family(kind: &InputKind) -> Option<CaptureDeviceKind> {
    match kind {
        InputKind::UvcH264 { .. } => Some(CaptureDeviceKind::UvcH264),
        InputKind::UvcH265 { .. } => Some(CaptureDeviceKind::UvcH265),
        InputKind::Mjpeg { .. } => Some(CaptureDeviceKind::Mjpeg),
        _ => None,
    }
}

/// The format `kind` opens a USB camera in; `None` for raw video.
pub(crate) fn media(kind: &InputKind) -> Option<&'static str> {
    devices::family_from_wire_kind(family(kind)?).map(devices::family_media_type)
}

pub(crate) fn preference(
    platform: HardwareKind,
    device: Option<&DiscoveredDevice>,
    owner: &OrientationOwner,
    direction: Option<SourceOrientation>,
) -> Result<CameraPreference, EngineError> {
    let family = (!owner.cleared).then_some(owner.family);
    let media = family
        .map(|family| devices::family_from_wire_kind(family).ok_or(Unavailable))
        .transpose()?
        .map(devices::family_media_type);
    Ok(CameraPreference {
        opened: owner.opened,
        id: owner.id.clone(),
        identity: owner.identity.clone(),
        media,
        portrait: direction == Some(SourceOrientation::Portrait),
        resolution: owner
            .resolution
            .as_deref()
            .map(cerastream_core::graph::config_mapping::resolution_from_wire)
            .transpose()
            .map_err(|_| Unavailable)?,
        framerate: owner
            .framerate
            .map(cerastream_core::graph::config_mapping::framerate_from_wire)
            .transpose()
            .map_err(|_| Unavailable)?,
        default_size: capture_default_resolution(platform, None, device, family, direction),
    })
}

impl Engine {
    pub(in crate::engine) fn prepare_orientation(
        &self,
        params: &mut StartParams,
    ) -> Result<(), EngineError> {
        let devices = self.present_devices();
        params.format_owner = super::resolve::format_owner(params, &devices);
        if params.source_orientation.is_none() {
            return Ok(());
        }
        let intent = super::capture_intent_from_pipeline(&params.pipeline)?;
        if super::network_leg(intent).is_some()
            || matches!(
                intent,
                super::CaptureIntent::TestPattern
                    | super::CaptureIntent::Explicit(cerastream_core::graph::SourceKind::Hdmi)
            )
        {
            params.source_orientation = None;
            return Ok(());
        }
        let device = devices
            .iter()
            .filter(|d| d.kind == cerastream_core::sources::DeviceKind::Video)
            .filter(|d| params.input_id.as_ref().is_none_or(|id| *id == d.id))
            .min_by_key(|d| &d.id)
            .ok_or(Unavailable)?;
        params.orientation_owner = owner(self.platform, params, device)?;
        if params.orientation_owner.is_none() {
            params.source_orientation = None;
        } else {
            let mode = configure(
                self.platform,
                params,
                Some(device),
                &mut session::resolve_overrides(params)?,
            )?;
            remember(params, device, mode);
        }
        Ok(())
    }
}

/// The oriented family these settings open on `device`; `None` for raw video.
fn camera_family(
    platform: HardwareKind,
    params: &StartParams,
    device: &DiscoveredDevice,
) -> Result<Option<CaptureDeviceKind>, EngineError> {
    let intent = super::capture_intent_from_pipeline(&params.pipeline)?;
    let kind = super::resolve_input_kind_in_mode(
        intent,
        device,
        &session::resolve_overrides(params)?,
        hardware::resolve_video_codec(params.codec, hardware::platform_profile(platform))?,
        super::requested_capture_mode(params.input_mode)?,
    )
    .map_err(|_| Unavailable)?;
    Ok(family(&kind))
}

/// The kind these settings open `device` in; `None` for a network input or the test pattern.
fn camera_kind(
    platform: HardwareKind,
    params: &StartParams,
    device: &DiscoveredDevice,
    request: &Overrides,
) -> Result<Option<InputKind>, EngineError> {
    let intent = super::capture_intent_from_pipeline(&params.pipeline)?;
    if super::network_leg(intent).is_some() || intent == super::CaptureIntent::TestPattern {
        return Ok(None);
    }
    super::resolve_input_kind_in_mode(
        intent,
        device,
        request,
        hardware::resolve_video_codec(params.codec, hardware::platform_profile(platform))?,
        super::requested_capture_mode(params.input_mode)?,
    )
    .map(Some)
}

fn owner(
    platform: HardwareKind,
    params: &StartParams,
    device: &DiscoveredDevice,
) -> Result<Option<OrientationOwner>, EngineError> {
    let Some(family) = camera_family(platform, params, device)? else {
        return Ok(None);
    };
    if !output_size::available(platform) {
        return Err(Unavailable);
    }
    Ok(Some(OrientationOwner {
        running: Vec::new(),
        opened: None,
        id: device.id.clone(),
        identity: identity(device),
        family,
        cleared: false,
        resolution: params.resolution.clone(),
        framerate: params.framerate,
    }))
}

pub(crate) fn configure(
    platform: HardwareKind,
    params: &StartParams,
    device: Option<&DiscoveredDevice>,
    request: &mut Overrides,
) -> Result<Option<ExactMode>, EngineError> {
    let active = device.filter(|d| params.input_id.as_ref().is_none_or(|id| *id == d.id));
    if params.orientation_owner.is_none() && params.source_orientation.is_none() {
        // Resolving the kind of a UVC camera is journaled, so ask only for one that can need it.
        let own = active.filter(|device| {
            let mut formats = device.caps_summary.media_types.iter();
            formats.any(|media| media != "video/x-raw" && lacks_standard_sizes(device, media))
        });
        // An input with no usable kind is refused where it is opened.
        return Ok(own.and_then(|device| {
            let kind = camera_kind(platform, params, device, request).ok()??;
            own_mode(platform, device, &kind, request)
        }));
    }
    let mut owner = match &params.orientation_owner {
        Some(owner) => owner.clone(),
        None => {
            let Some(device) = device else {
                return Ok(None);
            };
            let Some(owner) = owner(platform, params, device)? else {
                return Ok(None);
            };
            owner
        }
    };
    let original = active.filter(|d| owns(&owner.id, &owner.identity, d));
    if let Some(original) = original {
        owner.id.clone_from(&original.id);
    }
    // Output-only edits keep the established capture, not a new orientation
    // request. Only a fresh selection needs the direction supplied at Start.
    let direction = if owner.opened.is_none() {
        params.source_orientation
    } else {
        None
    };
    request.camera = Some(preference(platform, original, &owner, direction)?);
    request.running_cameras = running::bindings(&owner);
    let Some(active) = active else {
        return Ok(None);
    };
    let bound = bound(request, active).map(|p| p.media);
    if let Some(Some(media)) = bound {
        return resolve(active, Some(media), request);
    }
    let Some(kind) = camera_kind(platform, params, active, request)? else {
        return Ok(None);
    };
    if bound.is_some() {
        return resolve(active, media(&kind), request);
    }
    target_mode(platform, active, &kind, request)
}

/// A newly selected camera inherits the program ceilings, never the original
/// camera's orientation. Use the same tuple ranking for preflight and open.
pub(crate) fn target_mode(
    platform: HardwareKind,
    device: &DiscoveredDevice,
    kind: &InputKind,
    request: &Overrides,
) -> Result<Option<ExactMode>, EngineError> {
    let Some(media) = media(kind) else {
        return Ok(None);
    };
    let default = capture_default_resolution(platform, None, Some(device), family(kind), None);
    rank(
        device,
        media,
        Selection::Any,
        default,
        request,
        probe_deliverable_modes,
    )
    .map(Some)
    .map_err(|_| {
        crate::engine::held_devices::camera_unavailable(
            &device.id,
            cerastream_ipc::error::CaptureCause::UnsupportedFormat,
            "offers no deliverable mode within the requested resolution and frame rate",
        )
    })
}

/// The mode a camera opens in if it has none of the sizes a stream can be set to, as one with
/// only 4:3 sizes. Asking it for the size that is set could only fail. `None` for any other
/// camera. That one is asked for exactly that size if it is the chosen one.
pub(crate) fn own_mode(
    platform: HardwareKind,
    device: &DiscoveredDevice,
    kind: &InputKind,
    request: &Overrides,
) -> Option<ExactMode> {
    let mode = own_size(device, media(kind)?, request, probe_deliverable_modes)?;
    // Without bars the picture would be stretched, so the camera is refused instead.
    output_size::available(platform).then_some(mode)
}

/// Whether `device` lists sizes in this format, but none that a stream can be set to.
pub(super) fn lacks_standard_sizes(device: &DiscoveredDevice, media: &str) -> bool {
    let camera = preview_publish::idle_camera(device, |_| DeliverableModes::Unknown);
    let mut modes = camera
        .caps_entries
        .iter()
        .filter(|entry| entry.media_type == media)
        .peekable();
    // The encoder dialog does not offer a size at a rate that cannot be set, such as 15 fps.
    let settable = |rate: &String| rate_value(rate).is_some_and(|f| framerate_from_wire(f).is_ok());
    let standard = |mode: &CapsEntry| match mode.width.zip(mode.height) {
        Some(size) => {
            RESOLUTIONS.iter().any(|r| r.dims() == size) && mode.framerates.iter().any(settable)
        }
        // A size that is not spelled out can be a standard one.
        None => true,
    };
    modes.peek().is_some() && !modes.any(standard)
}

fn own_size(
    device: &DiscoveredDevice,
    media: &str,
    request: &Overrides,
    verdict: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Option<ExactMode> {
    let asked = request.resolution?;
    if !lacks_standard_sizes(device, media) {
        return None;
    }
    // With no rate set, a camera that has the size that is set can send it at any rate.
    let is_asked = |entry: &CapsEntry| {
        entry.media_type == media && entry.width.zip(entry.height) == Some(asked.dims())
    };
    if request.framerate.is_none() && device.caps_entries.iter().any(is_asked) {
        return None;
    }
    // A camera that is too large at every size is opened at the nearest and scaled down.
    RESOLUTIONS
        .into_iter()
        .skip_while(|tier| *tier != asked)
        .find_map(|tier| {
            let request = Overrides {
                resolution: Some(tier),
                ..request.clone()
            };
            rank(device, media, Selection::OwnSize, asked, &request, &verdict).ok()
        })
}

pub(crate) fn identity(device: &DiscoveredDevice) -> Option<String> {
    let stable = stable_identity(device);
    let serial = device.hardware_serial.as_ref().or(device.serial.as_ref());
    let group = device.physical_group_id.as_ref();
    (stable.is_some() || group.is_some() || serial.is_some())
        .then(|| format!("{stable:?}:{group:?}:{serial:?}"))
}

pub(crate) fn bound<'a>(
    request: &'a Overrides,
    device: &DiscoveredDevice,
) -> Option<&'a CameraPreference> {
    request
        .running_cameras
        .iter()
        .chain(request.camera.iter())
        .find(|p| owns(&p.id, &p.identity, device))
}

/// The mode a bound camera opens in, given the format it opens in.
pub(crate) fn resolve(
    device: &DiscoveredDevice,
    media: Option<&'static str>,
    request: &Overrides,
) -> Result<Option<ExactMode>, EngineError> {
    let (Some(p), Some(media)) = (bound(request, device), media) else {
        return Ok(None);
    };
    choose(
        device,
        media,
        p,
        &Overrides {
            resolution: p.resolution,
            framerate: p.framerate,
            ..Default::default()
        },
        probe_deliverable_modes,
    )
    .map(Some)
}

pub(super) fn fraction(text: &str) -> Option<(u32, u32)> {
    let (num, den) = text.split_once('/').unwrap_or((text, "1"));
    let pair = (num.parse().ok()?, den.parse().ok()?);
    (pair.0 > 0 && pair.1 > 0 && i32::try_from(pair.0).is_ok() && i32::try_from(pair.1).is_ok())
        .then_some(pair)
}

fn choose(
    device: &DiscoveredDevice,
    media: &str,
    p: &CameraPreference,
    request: &Overrides,
    verdict: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Result<ExactMode, EngineError> {
    rank(
        device,
        media,
        p.opened
            .map_or(Selection::Orientation(p.portrait), |(w, h, n, d)| {
                Selection::Established(ExactMode {
                    size: (w, h),
                    rate: (n, d),
                })
            }),
        p.default_size,
        request,
        verdict,
    )
    .map_err(|error| {
        if p.opened.is_some() {
            unavailable_mode(device)
        } else {
            error
        }
    })
}

pub(crate) fn unavailable_mode(device: &DiscoveredDevice) -> EngineError {
    crate::engine::held_devices::camera_unavailable(
        &device.id,
        cerastream_ipc::error::CaptureCause::UnsupportedFormat,
        "does not offer the requested capture mode",
    )
}

#[derive(Clone, Copy)]
enum Selection {
    Any,
    Orientation(bool),
    Established(ExactMode),
    /// Sizes that are no tier themselves, at the rate that is set. Each serves the tier its
    /// lines reach, as [`capture_default_resolution`] and CeraUI's encoder dialog count them.
    OwnSize,
}

// A listed rate can round to the wire preset and still exceed it.
fn within_ceiling(mode: ExactMode, ceiling: Option<f64>) -> bool {
    ceiling.is_none_or(|limit| mode.fps() <= limit)
}

fn rank(
    device: &DiscoveredDevice,
    media: &str,
    selection: Selection,
    default_size: cerastream_core::graph::Resolution,
    request: &Overrides,
    verdict: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Result<ExactMode, EngineError> {
    // Split lists before asking the plugin. A verdict on one size or rate
    // cannot authorize another, even within a single caps structure.
    let expanded = preview_publish::idle_camera(device, |_| DeliverableModes::Unknown);
    let entries = expanded
        .caps_entries
        .iter()
        .filter(|e| e.media_type == media)
        .flat_map(|entry| {
            entry
                .framerates
                .iter()
                .filter(|rate| fraction(rate).is_some())
                .map(|rate| {
                    let mut row = entry.clone();
                    row.framerates = vec![rate.clone()];
                    row
                })
        })
        .collect();
    let camera = expanded.with_caps_entries(entries);
    let answer = verdict(&camera);
    if is_uvc_compressed(media)
        && !matches!(&answer,DeliverableModes::Accepted(v) if v.judges(media))
    {
        return Err(Unavailable);
    }
    let modes = devices::current_modes(
        &camera,
        |_| cerastream_core::sources::DvProbe::Unsupported,
        |_| answer.clone(),
    );
    let max_rate = request.framerate.and_then(|r| rate_value(r.fraction()));
    let own = matches!(selection, Selection::OwnSize);
    let mut best = None;
    for entry in modes {
        let (Some(w), Some(h)) = (entry.width, entry.height) else {
            continue;
        };
        if entry.media_type != media
            || w == 0
            || h == 0
            || matches!(selection,Selection::Orientation(want) if (h>w)!=want)
        {
            continue;
        }
        let tier = if own {
            let reached = |r: &Resolution| r.dims().1 <= w.min(h);
            RESOLUTIONS
                .into_iter()
                .rfind(reached)
                .or(Some(Resolution::P480))
        } else {
            RESOLUTIONS.into_iter().find(|r| {
                let (x, y) = r.dims();
                w.max(h) <= x && w.min(h) <= y
            })
        };
        let Some(tier) = tier else {
            continue;
        };
        if request
            .resolution
            .is_some_and(|max| tier.dims() > max.dims())
        {
            continue;
        }
        for rate in &entry.framerates {
            let Some(rate) = fraction(rate) else { continue };
            let mode = ExactMode { size: (w, h), rate };
            if matches!(selection,Selection::Established(opened) if opened!=mode) {
                continue;
            }
            let wrong_rate = if own {
                request.framerate.is_some()
                    && framerate_from_wire(mode.fps()).ok() != request.framerate
            } else {
                !within_ceiling(mode, max_rate)
            };
            if wrong_rate
                || !camera.caps_entries.iter().any(|row| {
                    row.width.zip(row.height) == Some(mode.size)
                        && row
                            .framerates
                            .iter()
                            .any(|f| rate_value(f) == Some(mode.fps()))
                })
            {
                continue;
            }
            let key = (
                request.resolution.is_none() && tier == default_size,
                tier.dims(),
                w * h,
                w,
                max_rate.is_none() && mode.fps() == 30.0,
                mode.fps(),
            );
            if best.as_ref().is_none_or(|(old, _)| key > *old) {
                best = Some((key, mode));
            }
        }
    }
    best.map(|(_, mode)| mode).ok_or(Unavailable)
}

#[cfg(test)]
mod tests;
