//! Device -> wire mapping, capture-family classification, discovery projection,
//! and the `get-capabilities` report, extracted from the engine facade (E5, no
//! behavior change).

use cerastream_core::sources::{
    any_degenerate, probe_dv_timings, refine_entries, resolve_identities, CapsEntry, CapsSummary,
    DeviceIdentity, DeviceKind, DeviceRegistry, DiscoveredDevice, DvProbe, Transport,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    BitrateRangeCaps, CaptureCap, CaptureDevice, CaptureDeviceKind, DeviceTransport, EncoderCaps,
    GetCapabilitiesResult, LatencyRangeCaps, MediaClass, PlatformCaps, VideoSourceCap,
};

use super::encode::{bitrate_unit_str, codec_str};
use super::Engine;

/// Project a whole registry snapshot onto the wire, resolving the Todo-20 real
/// names / transport tags / stable identities in ONE batch so identical product
/// names de-duplicate by stable identity (never by enumeration order).
pub(crate) fn map_devices(devices: &[DiscoveredDevice]) -> Vec<CaptureDevice> {
    map_devices_with(devices, probe_dv_timings)
}

/// [`map_devices`] with the DV-timings probe injected, so the whole wire
/// projection can be driven against a known signal (or a known absence of one)
/// with no capture hardware present.
pub(crate) fn map_devices_with(
    devices: &[DiscoveredDevice],
    probe: impl Fn(&str) -> DvProbe + Copy,
) -> Vec<CaptureDevice> {
    let identities = resolve_identities(devices);
    devices
        .iter()
        .zip(identities.iter())
        .map(|(device, identity)| map_device(device, identity, probe))
        .collect()
}

pub(crate) fn map_device(
    device: &DiscoveredDevice,
    identity: &DeviceIdentity,
    probe: impl Fn(&str) -> DvProbe,
) -> CaptureDevice {
    CaptureDevice {
        input_id: device.id.clone(),
        device_path: device.path.clone().unwrap_or_else(|| device.id.clone()),
        display_name: device.display_name.clone(),
        media_class: match device.kind {
            DeviceKind::Video => MediaClass::Video,
            DeviceKind::Audio => MediaClass::Audio,
        },
        caps: caps_for(&current_modes(device, probe)),
        kind: Some(device_capture_kind(device)),
        alsa_card_id: device.alsa_card_id.clone(),
        product_name: identity.product_name.clone(),
        transport: identity.transport.map(transport_to_wire),
        stable_id: identity.stable_id.clone(),
        // Copied from the record, never re-derived: the sysfs walk already ran
        // at discovery, and a held camera has no v4l2 node left to walk here.
        physical_group_id: device.physical_group_id.clone(),
        hardware_serial: device.hardware_serial.clone(),
    }
}

/// A device's probed modes with v4l2 range BOUNDS replaced by the signal it is
/// actually carrying.
///
/// An HDMI receiver has no discrete modes to enumerate — its mode is whatever the
/// cable carries — so GStreamer reports the driver's declared `[min, max]` bounds
/// instead (`32768x32768`, `0/1`, `2147483647/1` on `rk_hdmirx`). Those are not
/// modes: reported as-is they clamp to a nonsense 4K ceiling with an EMPTY
/// framerate half. `VIDIOC_QUERY_DV_TIMINGS` answers what the ranges cannot, and
/// runs here — per `list-devices`, not once at discovery — so replugging a
/// different signal is reflected on the next enumeration.
///
/// A device with honest discrete caps is never opened: the probe is gated on
/// [`any_degenerate`].
pub(crate) fn current_modes(
    device: &DiscoveredDevice,
    probe: impl Fn(&str) -> DvProbe,
) -> Vec<CapsEntry> {
    if device.kind != DeviceKind::Video || !any_degenerate(&device.caps_entries) {
        return device.caps_entries.clone();
    }
    let Some(path) = device.path.as_deref() else {
        return device.caps_entries.clone();
    };
    refine_entries(&device.caps_entries, &probe(path))
}

fn transport_to_wire(transport: Transport) -> DeviceTransport {
    match transport {
        Transport::Usb => DeviceTransport::Usb,
        Transport::Hdmi => DeviceTransport::Hdmi,
        Transport::Bluetooth => DeviceTransport::Bluetooth,
        Transport::Onboard => DeviceTransport::Onboard,
    }
}

/// The most modes any one device reports in `list-devices`. Bounds the wire
/// payload (and the per-device projection cost) so a broken or pathological
/// device advertising thousands of `VIDIOC_ENUM_FRAMEINTERVALS` combinations can
/// never bloat the response or slow the enumeration of the OTHER devices.
pub(crate) const MAX_CAPS_PER_DEVICE: usize = 64;

/// Project a device's raw per-structure probed modes ([`CapsEntry`], one per
/// advertised media type = one v4l2 `VIDIOC_ENUM_FMT` format) onto the flat
/// `CaptureCap` list `list-devices` returns: ONE cap per real
/// `{media_type × width×height × framerate}` mode — the true
/// `VIDIOC_ENUM_FRAMESIZES` × `VIDIOC_ENUM_FRAMEINTERVALS` cross-product a v4l2
/// node enumerates, which the resolution/framerate-collapsing [`CapsSummary`]
/// cannot reconstruct. Duplicate modes are dropped and the list is bounded by
/// [`MAX_CAPS_PER_DEVICE`]; a device with no probed caps reports `caps: None`.
pub(crate) fn caps_for(entries: &[CapsEntry]) -> Option<Vec<CaptureCap>> {
    let mut caps: Vec<CaptureCap> = Vec::new();
    for entry in entries {
        let media_type = if entry.media_type.is_empty() {
            None
        } else {
            Some(entry.media_type.clone())
        };
        if entry.framerates.is_empty() {
            push_unique_cap(
                &mut caps,
                CaptureCap {
                    width: entry.width,
                    height: entry.height,
                    framerate: None,
                    media_type: media_type.clone(),
                },
            );
        } else {
            for framerate in &entry.framerates {
                push_unique_cap(
                    &mut caps,
                    CaptureCap {
                        width: entry.width,
                        height: entry.height,
                        framerate: Some(framerate.clone()),
                        media_type: media_type.clone(),
                    },
                );
            }
        }
        if caps.len() >= MAX_CAPS_PER_DEVICE {
            caps.truncate(MAX_CAPS_PER_DEVICE);
            break;
        }
    }
    if caps.is_empty() {
        None
    } else {
        Some(caps)
    }
}

/// Append `cap` unless the same mode is already present, dropping a mode a device
/// advertises twice (e.g. surfaced by two GStreamer providers).
pub(crate) fn push_unique_cap(caps: &mut Vec<CaptureCap>, cap: CaptureCap) {
    if !caps.contains(&cap) {
        caps.push(cap);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFamily {
    UvcH265,
    UvcH264,
    Mjpeg,
    Raw,
}

/// Resolve a device's capture family from its probed [`CapsSummary`], preferring
/// hardware-compressed UVC H.265 → H.264 (least USB bandwidth) → MJPEG → raw(YUY2)
/// — the DYNAMIC format resolution, never a hardcoded per-device map. `None` when
/// the device advertises no usable video media type.
pub(crate) fn capture_family_from_caps(caps: &CapsSummary) -> Option<CaptureFamily> {
    let has = |mt: &str| caps.media_types.iter().any(|m| m == mt);
    if has("video/x-h265") {
        Some(CaptureFamily::UvcH265)
    } else if has("video/x-h264") {
        Some(CaptureFamily::UvcH264)
    } else if has("image/jpeg") {
        Some(CaptureFamily::Mjpeg)
    } else if has("video/x-raw") {
        Some(CaptureFamily::Raw)
    } else {
        None
    }
}
pub(crate) fn capture_video_devices(registry: &DeviceRegistry) -> Vec<DiscoveredDevice> {
    registry
        .list()
        .into_iter()
        .filter(|d| d.kind == DeviceKind::Video)
        .cloned()
        .collect()
}

/// The engine's typed capture-device family for the wire `kind` field. A raw video
/// device is `Hdmi` ONLY when its kernel driver marks HDMI-RX, else `Camlink` —
/// never trust the display name (a USB "HDMI to USB-C" dongle carries HDMI in its
/// NAME but is a USB capture).
pub(crate) fn device_capture_kind(device: &DiscoveredDevice) -> CaptureDeviceKind {
    if device.kind == DeviceKind::Audio {
        return CaptureDeviceKind::Audio;
    }
    match capture_family_from_caps(&device.caps_summary) {
        Some(CaptureFamily::UvcH265) => CaptureDeviceKind::UvcH265,
        Some(CaptureFamily::UvcH264) => CaptureDeviceKind::UvcH264,
        Some(CaptureFamily::Mjpeg) => CaptureDeviceKind::Mjpeg,
        Some(CaptureFamily::Raw) | None => {
            if driver_is_hdmi_rx(device) {
                CaptureDeviceKind::Hdmi
            } else {
                CaptureDeviceKind::Camlink
            }
        }
    }
}

pub(crate) fn driver_is_hdmi_rx(device: &DiscoveredDevice) -> bool {
    device.platform_hints.driver.as_deref().is_some_and(|d| {
        let d = d.to_ascii_lowercase();
        d.contains("hdmirx") || d.contains("hdmi_rx") || d.contains("rk_hdmi")
    })
}

impl Engine {
    pub(crate) fn capabilities_impl(&self) -> Result<GetCapabilitiesResult, EngineError> {
        let profile = cerastream_hal::profile(self.platform);
        let caps = profile.capabilities();
        let source = if self.cfg.lock().platform.hardware.is_some() {
            "override"
        } else {
            "detected"
        };
        Ok(GetCapabilitiesResult {
            platform: PlatformCaps {
                supports_h265: caps.supports_h265,
                hardware_accelerated: caps.hardware_accelerated,
                max_resolution: format!(
                    "{}x{}",
                    caps.max_resolution.width, caps.max_resolution.height
                ),
                hardware_kind: Some(self.platform.as_str().to_owned()),
                source: Some(source.to_owned()),
            },
            encoder: EncoderCaps {
                codecs: vec![
                    codec_str(profile.h265_encoder().codec).to_owned(),
                    codec_str(profile.h264_encoder().codec).to_owned(),
                ],
                bitrate_range: BitrateRangeCaps {
                    min: caps.bitrate_range.min,
                    max: caps.bitrate_range.max,
                    unit: bitrate_unit_str(caps.bitrate_range.unit).to_owned(),
                },
            },
            sources: profile
                .supported_source_kinds()
                .iter()
                .map(|d| VideoSourceCap {
                    id: d.id.to_owned(),
                    supports_audio: d.supports_audio,
                    supports_resolution_override: d.supports_resolution_override,
                    supports_framerate_override: d.supports_framerate_override,
                    default_resolution: d.default_resolution.to_owned(),
                    default_framerate: d.default_framerate,
                })
                .collect(),
            audio_live_switch: Some(true),
            latency_range: Some(LatencyRangeCaps {
                min: cerastream_ipc::constants::LATENCY_MIN_MS,
                default: cerastream_ipc::constants::LATENCY_DEFAULT_MS,
                max: cerastream_ipc::constants::LATENCY_MAX_MS,
            }),
            fec_capable: Some(true),
            supported_profiles: Some(
                cerastream_ipc::constants::SUPPORTED_PROFILES
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
            ),
            profile_catalog_version: Some(
                cerastream_ipc::constants::PROFILE_CATALOG_VERSION.to_owned(),
            ),
            preview: self.preview_availability.get().cloned(),
            network_embedded_audio: Some(true),
            features: Some(
                cerastream_ipc::constants::ENGINE_FEATURES
                    .iter()
                    .map(|f| (*f).to_owned())
                    .collect(),
            ),
        })
    }
}
