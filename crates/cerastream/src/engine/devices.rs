//! Device -> wire mapping, capture-family classification, discovery projection,
//! and the `get-capabilities` report, extracted from the engine facade (E5, no
//! behavior change).

use super::composition::CompositionReadiness;
use cerastream_core::config::AudioBackend;
use cerastream_core::graph;
use cerastream_core::sources::{
    probe_deliverable_modes, probe_dv_timings, resolve_identities, CapsEntry, CapsSummary,
    DeliverableModes, DeviceIdentity, DeviceKind, DeviceRegistry, DiscoveredDevice, DvProbe,
    Transport,
};
use cerastream_hal::platform::Slot;
use cerastream_ipc::constants::{
    COMPOSITION_FEATURE, COMPOSITION_GEOMETRY_FEATURE, ENGINE_FEATURES, PIPEWIRE_CAPTURE_FEATURE,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    AudioBackendsCaps, BitrateRangeCaps, CaptureCap, CaptureDevice, CaptureDeviceKind, CaptureMode,
    DeviceTransport, EncoderCapability, EncoderCaps, EncoderGateStatus, EncoderGates,
    GetCapabilitiesResult, LatencyRangeCaps, MediaClass, PixelPaths, PlatformCaps, VideoSourceCap,
};

/// Per-`list-devices` mode resolution: the DV-timings current-signal probe and
/// the capture element's deliverable-mode verdict.
pub(crate) mod modes;
#[cfg(test)]
#[path = "devices/tests/qualification.rs"]
mod qualification_tests;

#[cfg(test)]
#[path = "devices/tests/capability_snapshots.rs"]
mod capability_snapshots_tests;

#[cfg(test)]
mod classification_tests;

use super::encode::{bitrate_unit_str, codec_str};
use super::Engine;
pub(crate) use modes::current_modes;
#[cfg(test)]
pub(crate) use modes::no_deliverable_verdict;

/// Project a whole registry snapshot onto the wire, resolving the Todo-20 real
/// names / transport tags / stable identities in ONE batch so identical product
/// names de-duplicate by stable identity (never by enumeration order).
pub(crate) fn map_devices(devices: &[DiscoveredDevice]) -> Vec<CaptureDevice> {
    map_devices_with(devices, probe_dv_timings, probe_deliverable_modes)
}

/// [`map_devices`] that opens no device in `held`: those rows keep what both
/// probes answer for a device they cannot open, the advertised modes.
pub(crate) fn map_devices_except(
    devices: &[DiscoveredDevice],
    held: &[String],
    probe: impl Fn(&str) -> DvProbe + Copy,
) -> Vec<CaptureDevice> {
    let open = |id: &str| !held.iter().any(|held| held == id);
    map_devices_with(
        devices,
        |path| {
            let held_path = devices
                .iter()
                .any(|device| device.path.as_deref() == Some(path) && !open(&device.id));
            if held_path {
                DvProbe::Unsupported
            } else {
                probe(path)
            }
        },
        |device| {
            if open(&device.id) {
                probe_deliverable_modes(device)
            } else {
                DeliverableModes::Unknown
            }
        },
    )
}

/// [`map_devices`] with both capability probes injected, so the whole wire
/// projection can be driven against a known signal (or a known absence of one)
/// and a known capture-element verdict with no capture hardware — and no
/// installed GStreamer plugin — present.
pub(crate) fn map_devices_with(
    devices: &[DiscoveredDevice],
    probe: impl Fn(&str) -> DvProbe + Copy,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes + Copy,
) -> Vec<CaptureDevice> {
    let identities = resolve_identities(devices);
    devices
        .iter()
        .zip(identities.iter())
        .map(|(device, identity)| map_device(device, identity, probe, deliverable))
        .collect()
}

pub(crate) fn map_device(
    device: &DiscoveredDevice,
    identity: &DeviceIdentity,
    probe: impl Fn(&str) -> DvProbe,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> CaptureDevice {
    let resolved = current_modes(device, probe, deliverable);
    CaptureDevice {
        input_id: device.id.clone(),
        device_path: device.path.clone().unwrap_or_else(|| device.id.clone()),
        display_name: device.display_name.clone(),
        media_class: match device.kind {
            DeviceKind::Video => MediaClass::Video,
            DeviceKind::Audio => MediaClass::Audio,
        },
        caps: caps_for(&resolved),
        kind: Some(device_capture_kind(device)),
        modes: modes_for(device, &resolved),
        alsa_card_id: device.alsa_card_id.clone(),
        product_name: identity.product_name.clone(),
        transport: identity.transport.map(transport_to_wire),
        stable_id: identity.stable_id.clone(),
        // Copied from the record, never re-derived: the sysfs walk already ran
        // at discovery, and a held camera has no v4l2 node left to walk here.
        physical_group_id: device.physical_group_id.clone(),
        hardware_serial: device.hardware_serial.clone(),
        device_address: device.device_address.clone(),
    }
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
                    media_type,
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

/// Project a device's resolved modes onto the additive per-family `modes` list:
/// one [`CaptureMode`] per STARTABLE media type, each carrying only its own
/// `{width × height × framerate}` ladder.
///
/// This is the fix for the dual-format camera. The scalar `kind` can name only the
/// highest-precedence family, so a DJI Osmo — which carries H.264 AND MJPEG on the
/// same node, selected by `VIDIOC_S_FMT` pixelformat — was classified `uvc_h264`
/// and its MJPEG ladder was unreachable. Here the split that already exists in the
/// probed entries is PROJECTED rather than collapsed.
///
/// Ordering follows the same precedence [`capture_family_from_caps`] applies, so
/// `modes[0]` is always the family `kind` names — the invariant a consumer relies
/// on to render the default selection.
///
/// A media type that maps to no startable capture family (raw, or anything
/// unrecognized) contributes NO mode: the list is what the operator may SELECT,
/// and offering a family the engine cannot drive would be a promise the start path
/// breaks. A device with no probed caps reports `modes: None`, never `Some([])`.
pub(crate) fn modes_for(
    device: &DiscoveredDevice,
    entries: &[CapsEntry],
) -> Option<Vec<CaptureMode>> {
    if device.kind != DeviceKind::Video {
        return None;
    }
    let mut modes: Vec<CaptureMode> = Vec::new();
    for family in MODE_PRECEDENCE {
        let media_type = family_media_type(family);
        let ladder: Vec<CapsEntry> = entries
            .iter()
            .filter(|e| e.media_type == media_type)
            .cloned()
            .collect();
        if ladder.is_empty() {
            continue;
        }
        let Some(caps) = caps_for(&ladder) else {
            continue;
        };
        modes.push(CaptureMode {
            media_type: media_type.to_string(),
            pipeline_kind: family_wire_kind(family),
            caps,
        });
    }
    (!modes.is_empty()).then_some(modes)
}

/// The startable capture families, in the SAME precedence order
/// [`capture_family_from_caps`] resolves — least USB bandwidth first. `Raw` is
/// absent by design: it is not a selectable mode family (it maps to
/// `Hdmi`/`Camlink`, which the operator picks by choosing the DEVICE, not a mode).
const MODE_PRECEDENCE: [CaptureFamily; 3] = [
    CaptureFamily::UvcH265,
    CaptureFamily::UvcH264,
    CaptureFamily::Mjpeg,
];

/// The GStreamer media type a selectable capture family is carried by.
pub(crate) fn family_media_type(family: CaptureFamily) -> &'static str {
    match family {
        CaptureFamily::UvcH265 => graph::VideoCodec::H265.info().media_type,
        CaptureFamily::UvcH264 => graph::VideoCodec::H264.info().media_type,
        CaptureFamily::Mjpeg => "image/jpeg",
        CaptureFamily::Raw => "video/x-raw",
    }
}

/// The wire `pipeline_kind` a caller echoes back as `start.input_mode` to select
/// this family.
pub(crate) fn family_wire_kind(family: CaptureFamily) -> CaptureDeviceKind {
    match family {
        CaptureFamily::UvcH265 => CaptureDeviceKind::UvcH265,
        CaptureFamily::UvcH264 => CaptureDeviceKind::UvcH264,
        CaptureFamily::Mjpeg => CaptureDeviceKind::Mjpeg,
        CaptureFamily::Raw => CaptureDeviceKind::RawVideo,
    }
}

/// The capture family a wire `input_mode` selects, or `None` for a value that
/// names no selectable family (`hdmi`, `camlink`, `audio`, `test`, `network`).
pub(crate) fn family_from_wire_kind(kind: CaptureDeviceKind) -> Option<CaptureFamily> {
    match kind {
        CaptureDeviceKind::UvcH265 => Some(CaptureFamily::UvcH265),
        CaptureDeviceKind::UvcH264 => Some(CaptureFamily::UvcH264),
        CaptureDeviceKind::Mjpeg => Some(CaptureFamily::Mjpeg),
        CaptureDeviceKind::Hdmi
        | CaptureDeviceKind::Camlink
        | CaptureDeviceKind::RawVideo
        | CaptureDeviceKind::Unknown
        | CaptureDeviceKind::Audio
        | CaptureDeviceKind::Test
        | CaptureDeviceKind::Network => None,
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
/// device is HDMI-RX by driver, Cam Link by identity, otherwise generic raw video.
/// A capless node is unknown unless the HDMI-RX driver identifies a signal-less port.
pub(crate) fn device_capture_kind(device: &DiscoveredDevice) -> CaptureDeviceKind {
    if device.kind == DeviceKind::Audio {
        return CaptureDeviceKind::Audio;
    }
    match capture_family_from_caps(&device.caps_summary) {
        Some(CaptureFamily::UvcH265) => CaptureDeviceKind::UvcH265,
        Some(CaptureFamily::UvcH264) => CaptureDeviceKind::UvcH264,
        Some(CaptureFamily::Mjpeg) => CaptureDeviceKind::Mjpeg,
        Some(CaptureFamily::Raw) => {
            if driver_is_hdmi_rx(device) {
                CaptureDeviceKind::Hdmi
            } else if device_is_camlink(device) {
                CaptureDeviceKind::Camlink
            } else {
                CaptureDeviceKind::RawVideo
            }
        }
        None => {
            if driver_is_hdmi_rx(device) {
                CaptureDeviceKind::Hdmi
            } else {
                CaptureDeviceKind::Unknown
            }
        }
    }
}

/// Reuse discovery's normalized USB pair; the card name corroborates, never
/// substitutes for, that identity. No projection-time sysfs or USB probing.
pub(crate) fn device_is_camlink(device: &DiscoveredDevice) -> bool {
    cerastream_core::sources::uvc_device_selector(device).as_deref() == Some("0fd9:0066")
        && device
            .display_name
            .trim()
            .eq_ignore_ascii_case("Cam Link 4K")
}

pub(crate) fn driver_is_hdmi_rx(device: &DiscoveredDevice) -> bool {
    device.platform_hints.driver.as_deref().is_some_and(|d| {
        let d = d.to_ascii_lowercase();
        d.contains("hdmirx") || d.contains("hdmi_rx") || d.contains("rk_hdmi")
    })
}

impl Engine {
    pub(crate) fn capabilities_impl(&self) -> Result<GetCapabilitiesResult, EngineError> {
        let compatible = (super::hardware::HardwareProbes::real().device_tree_compatible)();
        self.capabilities_impl_with_composition(
            super::composition::readiness(self.plan),
            compatible.as_deref(),
        )
    }

    fn capabilities_impl_with_composition(
        &self,
        readiness: impl Into<CompositionReadiness>,
        compatible: Option<&str>,
    ) -> Result<GetCapabilitiesResult, EngineError> {
        self.capabilities_impl_with_audio_mix(readiness, compatible, super::audio_mix::available())
    }

    pub(super) fn capabilities_impl_with_audio_mix(
        &self,
        readiness: impl Into<CompositionReadiness>,
        compatible: Option<&str>,
        audio_mix_ready: bool,
    ) -> Result<GetCapabilitiesResult, EngineError> {
        let readiness = readiness.into();
        let composition = self.composition_available(readiness.composition);
        let profile = cerastream_hal::profile(self.platform);
        let caps = profile.capabilities();
        let encoders: Vec<_> = [profile.h265_encoder(), profile.h264_encoder()]
            .into_iter()
            .filter(|encoder| self.plan.provider(Slot::Encode(encoder.codec)).is_ok())
            .collect();
        let source = if self.cfg.lock().platform.hardware.is_some() {
            "override"
        } else {
            "detected"
        };
        let persisted_backend = self.cfg.lock().audio.backend;
        let active_backend =
            self.inner
                .lock()
                .current_params
                .as_ref()
                .map_or(persisted_backend, |params| {
                    super::audio_backend::effective_audio_backend(
                        persisted_backend,
                        params.audio.as_ref(),
                    )
                });
        let supported_audio_backends = [AudioBackend::Alsa, AudioBackend::Pipewire]
            .into_iter()
            .filter(|backend| graph::audio_backend_available(*backend))
            .map(super::audio_backend::backend_to_wire)
            .collect();
        Ok(GetCapabilitiesResult {
            // Only the serving connection can supply a usable handle.
            prepare_handle: Some(None),
            audio_mix: audio_mix_ready.then_some(cerastream_ipc::messages::AudioMixCaps {
                max_inputs: cerastream_ipc::constants::AUDIO_MIX_MAX_INPUTS,
                max_tracks: cerastream_ipc::constants::AUDIO_MIX_MAX_TRACKS,
                gain_db_min: cerastream_ipc::constants::AUDIO_GAIN_DB_MIN,
                gain_db_max: cerastream_ipc::constants::AUDIO_GAIN_DB_MAX,
                delay_ms_max: cerastream_ipc::constants::AUDIO_DELAY_MAX_MS,
            }),
            platform: PlatformCaps {
                supports_h265: caps.supports_h265,
                hardware_accelerated: caps.hardware_accelerated,
                max_resolution: format!(
                    "{}x{}",
                    caps.max_resolution.width, caps.max_resolution.height
                ),
                hardware_kind: Some(self.platform.as_str().to_owned()),
                source: Some(source.to_owned()),
                converter: Some(super::converter_preflight::capability(
                    profile.capture_normalization(),
                )),
            },
            encoder: EncoderCaps {
                default_codec: Some(
                    super::encode::video_codec_label(super::hardware::default_video_codec(
                        super::hardware::platform_profile(self.platform),
                    ))
                    .to_owned(),
                ),
                codecs: encoders
                    .iter()
                    .map(|encoder| codec_str(encoder.codec).to_owned())
                    .collect(),
                bitrate_range: BitrateRangeCaps {
                    min: caps.bitrate_range.min,
                    max: caps.bitrate_range.max,
                    unit: bitrate_unit_str(caps.bitrate_range.unit).to_owned(),
                },
            },
            encoders: encoders
                .into_iter()
                .map(|encoder| EncoderCapability {
                    codec: codec_str(encoder.codec).to_owned(),
                    max_resolution: format!(
                        "{}x{}",
                        caps.max_resolution.width, caps.max_resolution.height
                    ),
                    max_framerate: caps.max_framerate,
                    formats: encoder
                        .input_formats
                        .iter()
                        .map(|format| (*format).to_owned())
                        .collect(),
                    gates: encoder_4k60_gate(self.platform, encoder.codec, compatible),
                })
                .collect(),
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
            audio_backends: Some(AudioBackendsCaps {
                supported: supported_audio_backends,
                active: super::audio_backend::backend_to_wire(active_backend),
            }),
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
            preview: self.preview_capability_report(),
            network_embedded_audio: Some(true),
            features: Some(
                advertised_features(
                    self.pipewire_capture_available(),
                    CompositionReadiness {
                        composition,
                        geometry: readiness.geometry,
                    },
                    self.mic_routes_ready(),
                )
                .into_iter()
                .filter(|feature| {
                    !matches!(
                        feature.as_str(),
                        cerastream_ipc::constants::PICTURE_SHAPE_FEATURE
                            | cerastream_ipc::constants::SOURCE_ORIENTATION_FEATURE
                    ) || super::output_size::available(self.platform)
                })
                .filter(|feature| {
                    audio_mix_ready
                        || (feature != cerastream_ipc::constants::AUDIO_MIX_FEATURE
                            && feature
                                != cerastream_ipc::constants::AUDIO_MIX_SOURCE_FOLLOW_FEATURE)
                })
                .collect(),
            ),
            pixel_paths: self.plan.sealed().then_some(PixelPaths::SiliconOnly),
        })
    }

    /// PipeWire capture is advertised only when the engine is BOTH configured for
    /// it and running on an image that installs `pipewiresrc` — the availability
    /// half is the graph builder's own check, so the token can never promise a
    /// capture path the next `start` would reject.
    fn pipewire_capture_available(&self) -> bool {
        let backend = self.cfg.lock().audio.backend;
        backend == AudioBackend::Pipewire && graph::audio_backend_available(backend)
    }

    fn composition_available(&self, backend_ready: bool) -> bool {
        if self.plan.provider(Slot::Compose).is_err() || !backend_ready {
            return false;
        }
        // A lost secondary degrades a running composition, not its support.
        // Withdrawing the token here would invite clients to clear its config.
        if self
            .inner
            .lock()
            .session
            .as_ref()
            .is_some_and(|session| session.composition.is_some())
        {
            return true;
        }
        let present = self.present_devices();
        let mut eligible = present.iter().filter(|device| {
            device.kind == DeviceKind::Video
                && match capture_family_from_caps(&device.caps_summary) {
                    Some(
                        CaptureFamily::UvcH264 | CaptureFamily::UvcH265 | CaptureFamily::Mjpeg,
                    ) => true,
                    Some(CaptureFamily::Raw) => {
                        driver_is_hdmi_rx(device) || device_is_camlink(device)
                    }
                    None => false,
                }
        });
        // Reuse Auto's admission: generic raw and capless nodes cannot form legs.
        // Presence does not assert PLAYING: no-signal/busy remain probe outcomes.
        let Some(first) = eligible.next() else {
            return false;
        };
        eligible.any(|device| device.id != first.id)
    }

    #[cfg(test)]
    pub(crate) fn capabilities_with_composition_for_test(
        &self,
        composition: impl Into<CompositionReadiness>,
    ) -> Result<GetCapabilitiesResult, EngineError> {
        self.capabilities_impl_with_composition(composition, None)
    }
}

fn encoder_4k60_gate(
    platform: cerastream_hal::HardwareKind,
    codec: cerastream_hal::Codec,
    compatible: Option<&str>,
) -> EncoderGates {
    use cerastream_hal::platform::{board_from_compatible, qualification, Qualification};

    match qualification(platform, compatible.and_then(board_from_compatible), codec) {
        Qualification::Measured { reason } => EncoderGates {
            four_k_60: EncoderGateStatus::Measured,
            reason: Some(reason),
        },
        Qualification::Untested { reason } => EncoderGates {
            four_k_60: EncoderGateStatus::Untested,
            reason: Some(reason),
        },
    }
}

/// The catalog minus every token this engine cannot honour as configured.
///
/// A consumer gates fail-closed on the wire array, so an unconditional catalog
/// would invite a call the engine refuses — the same failure the token exists to
/// prevent, inverted.
pub(crate) fn advertised_features(
    pipewire_capture: bool,
    readiness: impl Into<CompositionReadiness>,
    mic_routes: bool,
) -> Vec<String> {
    let readiness = readiness.into();
    ENGINE_FEATURES
        .iter()
        .filter(|feature| {
            (pipewire_capture || **feature != PIPEWIRE_CAPTURE_FEATURE)
                && (readiness.composition || **feature != COMPOSITION_FEATURE)
                && ((readiness.composition && readiness.geometry)
                    || **feature != COMPOSITION_GEOMETRY_FEATURE)
                && (mic_routes || **feature != cerastream_ipc::constants::MIC_ROUTE_CHECK_FEATURE)
        })
        .map(|feature| (*feature).to_owned())
        .collect()
}
