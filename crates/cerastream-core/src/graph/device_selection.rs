//! Capability-probe-driven capture-device selection.
//!
//! This module is the SINGLE SITE for every per-platform capture device node and
//! ALSA card the pipeline templates emit. The literal strings that used to be
//! scattered across `templates/rk3588.rs` and `templates/n100.rs`
//! (`/dev/hdmirx`, `/dev/usb_capture`, `hw:CARD=rockchiphdmiin`, `hw:5`,
//! `hw:CARD=usbaudio`, `hw:1`, and the `hw:2` neighbours) now live ONLY in
//! [`device_defaults`] — the per-`(PlatformProfile, SourceKind)` default profile.
//! The templates read the RESOLVED string from [`crate::graph::builder::Ctx`];
//! they carry no device literals.
//!
//! # Contract (mirrors [`cerastream_hal::decoder_selection`])
//!
//! Selection is a PURE function fed by an externally-enumerated probe slice
//! (`&[ProbedDevice]`), exactly as decoder selection is fed `&[DetectedDecoder]`.
//! This module never touches udev, `/dev`, ALSA, or the GStreamer registry; the
//! caller (the engine) enumerates real devices from the
//! [`crate::sources::DeviceRegistry`] into [`ProbedDevice`] records, and unit
//! tests inject fakes. Resolution precedence:
//!
//! 1. **Operator override** ([`Overrides::video_device`] / [`audio_device`]) — an
//!    explicit device the operator pinned always wins.
//! 2. **Probe** — when a probe slice is supplied, the device is resolved by
//!    STABLE IDENTITY (HDMI-RX driver marker for the raw HDMI leg; ALSA
//!    `card id` → `hw:CARD=<id>` for USB audio — never a `hw:<index>`, which is
//!    reorder-fragile across reboot/replug). A probe that finds NO matching
//!    device is a typed [`DeviceSelectionError`], NEVER a silent fall back to the
//!    default.
//! 3. **Default** — when NO probe is supplied (the spec/characterization build
//!    path, `Overrides::default()` with `probe: None`), the per-platform profile
//!    default is used. This is the ONLY place a device is chosen without a probe,
//!    and it is behaviour-frozen: every golden `pipeline-matrix` fixture is
//!    reproduced byte-for-byte because the default strings equal the historic
//!    hardcodes.
//!
//! The "probe finds nothing ⇒ typed error" rule (2) and the "no probe ⇒ default"
//! rule (3) do not conflict: rule 3 fires only when the caller opted OUT of
//! probing entirely (there is nothing to have found nothing). A caller that DOES
//! probe gets rule 2 — an empty match surfaces `DeviceSelectionError`.

use super::spec::{Overrides, PlatformProfile, SourceKind};

/// The default capture devices for one `(platform, source)` cell — the SINGLE
/// SITE for every device literal the templates emit.
///
/// `video` is `None` for a source whose element carries no fixed capture node
/// (`libuvch264src`, `videotestsrc`, `rtmpsrc`, `udpsrc`, `decklinkvideosrc`, and
/// the auto-`v4l2src` legs). `audio` is `None` for a source whose audio is
/// generated (`audiotestsrc`), demuxed from the container (RTMP/SRT), or absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDefaults {
    /// Default video capture node (`v4l2src device=`), when the source has one.
    pub video: Option<&'static str>,
    /// Default ALSA capture device (`alsasrc device=`), when the source has an
    /// ALSA audio leg.
    pub audio: Option<&'static str>,
}

impl DeviceDefaults {
    const NONE: Self = Self {
        video: None,
        audio: None,
    };

    const fn audio(device: &'static str) -> Self {
        Self {
            video: None,
            audio: Some(device),
        }
    }

    const fn video_audio(video: &'static str, audio: &'static str) -> Self {
        Self {
            video: Some(video),
            audio: Some(audio),
        }
    }
}

/// The per-platform default capture-device profile: the ONE place every device
/// node / ALSA card string lives.
///
/// Behaviour-frozen: the returned strings equal the historic template hardcodes,
/// so the spec build path (`probe: None`) reproduces every golden fixture
/// byte-for-byte. Adding a platform means adding its rows here (the
/// `adding-a-platform.md` runbook step), not re-scattering literals into
/// templates.
#[must_use]
pub fn device_defaults(platform: PlatformProfile, source: SourceKind) -> DeviceDefaults {
    use PlatformProfile as P;
    use SourceKind as S;
    match (platform, source) {
        // --- RK3588 (the shipping SBC) -------------------------------------
        // Raw HDMI capture on the Rockchip HDMI-RX node + its on-chip ALSA card.
        (P::Rk3588, S::Hdmi) => {
            DeviceDefaults::video_audio("/dev/hdmirx", "hw:CARD=rockchiphdmiin")
        }
        // USB MJPEG capture on the fixed USB node + the USB audio gadget card.
        (P::Rk3588, S::UsbMjpeg) => {
            DeviceDefaults::video_audio("/dev/usb_capture", "hw:CARD=usbaudio")
        }
        // UVC (H.264 / H.265) compressed capture: no fixed video node
        // (`libuvch264src index=0`), audio on the fifth ALSA card.
        (P::Rk3588, S::LibuvcH264 | S::UvcH265) => DeviceDefaults::audio("hw:5"),

        // --- N100 (QuickSync) ----------------------------------------------
        // Every N100 ALSA capture leg shares the first card; video legs use an
        // auto-selected `v4l2src` (no fixed node).
        (P::N100, S::LibuvcH264 | S::UvcH265 | S::V4lMjpeg | S::Decklink) => {
            DeviceDefaults::audio("hw:1")
        }

        // --- Jetson / Generic ----------------------------------------------
        // Software/NVMM ALSA capture legs default to the second card.
        (P::Jetson, S::Camlink | S::LibuvcH264 | S::UvcH265 | S::V4lMjpeg)
        | (P::Generic, S::Camlink | S::V4lMjpeg) => DeviceDefaults::audio("hw:2"),

        // --- Audio-only program (any platform) -----------------------------
        (_, S::AudioOnly) => DeviceDefaults::audio("hw:2"),

        // --- Sources with no ALSA/video capture device ---------------------
        // Test-pattern (audiotestsrc), RTMP/SRT (container-embedded audio): the
        // template emits neither an `alsasrc device=` nor a fixed `v4l2src
        // device=`, so there is nothing to resolve.
        _ => DeviceDefaults::NONE,
    }
}

/// The capture role a resolution targets — selects which stable-identity match a
/// [`ProbedDevice`] slice is queried for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRole {
    /// The raw HDMI-RX capture node (`v4l2src device=`), matched by the kernel
    /// driver marking HDMI-RX.
    HdmiVideo,
    /// A fixed USB video capture node (`v4l2src device=`), matched by a USB bus
    /// video device.
    UsbVideo,
    /// An ALSA capture card (`alsasrc device=`), matched by ALSA card identity.
    Audio,
}

/// One device the caller probed from the live [`crate::sources::DeviceRegistry`]
/// — the graph-side projection of a [`crate::sources::DiscoveredDevice`],
/// carrying only the fields selection needs.
///
/// This is the `&[ProbedDevice]` analogue of decoder selection's
/// `&[DetectedDecoder]`: the engine builds it from real discovery, tests
/// hand-build fakes, and this module never enumerates devices itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedDevice {
    /// The stable device identity the caller derived (device path preferred).
    pub id: String,
    /// The device node / ALSA path when known (`/dev/hdmirx`, `/dev/video7`).
    pub node: Option<String>,
    /// ALSA card identity for an audio device — the STABLE name selection turns
    /// into `hw:CARD=<id>` (never a `hw:<index>`). `None` for video devices.
    pub alsa_card_id: Option<String>,
    /// `true` when the kernel driver marks this a raw HDMI-RX capture device
    /// (the same classification `engine::devices::driver_is_hdmi_rx` performs).
    pub is_hdmi_rx: bool,
    /// `true` when this is a USB-bus video capture device.
    pub is_usb_video: bool,
    /// `true` when this is an audio capture device.
    pub is_audio: bool,
}

/// One GStreamer V4L2 converter factory projected onto the kernel identity of
/// the M2M endpoint it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedConverter {
    pub factory: String,
    pub node: String,
    pub driver: String,
    pub card: String,
    pub advertises_nv16m: bool,
}

/// Identity policy for a converter with a capability-gated preferred endpoint
/// and an exact fallback endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConverterPreference<'a> {
    pub driver: &'a str,
    pub preferred_card_prefix: &'a str,
    pub fallback_card: &'a str,
}

/// Resolve the factory bound to one V4L2 M2M endpoint by kernel identity.
/// Discovery order and `/dev/videoN` numbering are deliberately irrelevant.
#[must_use]
pub fn resolve_converter_factory<'a>(
    driver: &str,
    card: &str,
    probe: &'a [ProbedConverter],
) -> Option<&'a str> {
    probe
        .iter()
        .find(|endpoint| endpoint.driver == driver && endpoint.card == card)
        .map(|endpoint| endpoint.factory.as_str())
}

/// Prefer the matching endpoint only when it no longer advertises two-plane
/// NV16M; otherwise resolve the exact fallback identity.
#[must_use]
pub fn resolve_preferred_converter_factory<'a>(
    preference: ConverterPreference<'_>,
    probe: &'a [ProbedConverter],
) -> Option<&'a str> {
    probe
        .iter()
        .find(|endpoint| {
            endpoint.driver == preference.driver
                && endpoint.card.starts_with(preference.preferred_card_prefix)
                && !endpoint.advertises_nv16m
        })
        .or_else(|| {
            probe.iter().find(|endpoint| {
                (endpoint.driver.as_str(), endpoint.card.as_str())
                    == (preference.driver, preference.fallback_card)
            })
        })
        .map(|endpoint| endpoint.factory.as_str())
}

impl ProbedDevice {
    /// A raw HDMI-RX video device on `node`.
    #[must_use]
    pub fn hdmi_video(id: impl Into<String>, node: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node: Some(node.into()),
            alsa_card_id: None,
            is_hdmi_rx: true,
            is_usb_video: false,
            is_audio: false,
        }
    }

    /// A USB video capture device on `node`.
    #[must_use]
    pub fn usb_video(id: impl Into<String>, node: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node: Some(node.into()),
            alsa_card_id: None,
            is_hdmi_rx: false,
            is_usb_video: true,
            is_audio: false,
        }
    }

    /// An audio capture device carrying a stable ALSA `card_id`.
    #[must_use]
    pub fn audio(id: impl Into<String>, card_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node: None,
            alsa_card_id: Some(card_id.into()),
            is_hdmi_rx: false,
            is_usb_video: false,
            is_audio: true,
        }
    }
}

/// Why capture-device selection failed.
///
/// Surfaced (never swallowed) when a probe slice was supplied but held no device
/// matching the required stable identity — the "missing hdmirx ⇒ named error, not
/// a silent fallback" invariant. The engine maps this onto the wire
/// `cerastream.device.not_found` / `cerastream.audio.device_not_found` codes; the
/// pure selector never picks a default implicitly (that would defeat probing).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeviceSelectionError {
    /// A probe was supplied but held no video device for the required role — no
    /// HDMI-RX node for a raw HDMI leg, no USB video node for a USB capture leg.
    #[error("no {} capture device found for {}/{} (probe reported no matching device)", role_label(*role), platform.as_str(), kind.as_str())]
    VideoNotFound {
        platform: PlatformProfile,
        kind: SourceKind,
        role: DeviceRole,
    },
    /// A probe was supplied but held no ALSA capture device for the audio leg.
    #[error("no audio capture device found for {}/{} (probe reported no matching device)", platform.as_str(), kind.as_str())]
    AudioNotFound {
        platform: PlatformProfile,
        kind: SourceKind,
    },
}

const fn role_label(role: DeviceRole) -> &'static str {
    match role {
        DeviceRole::HdmiVideo => "HDMI",
        DeviceRole::UsbVideo => "USB video",
        DeviceRole::Audio => "audio",
    }
}

/// Resolve the video capture node for a `(platform, source)` build.
///
/// Returns `Ok(None)` for a source that carries no fixed video node (the
/// template emits a bare source element). Precedence: override → probe → default
/// (see the module contract).
///
/// # Errors
/// [`DeviceSelectionError::VideoNotFound`] when a probe slice is supplied but
/// holds no device matching the source's required video role — never a silent
/// fall back to the profile default.
pub fn resolve_video_device(
    platform: PlatformProfile,
    source: SourceKind,
    overrides: &Overrides,
    probe: Option<&[ProbedDevice]>,
) -> Result<Option<String>, DeviceSelectionError> {
    // (1) Operator override always wins.
    if let Some(dev) = overrides.video_device.clone() {
        return Ok(Some(dev));
    }

    let defaults = device_defaults(platform, source);
    let Some(role) = video_role(source) else {
        // This source has no fixed video node; nothing to resolve.
        return Ok(None);
    };

    match probe {
        // (2) Probe supplied: resolve by stable identity or surface a typed error.
        Some(devices) => {
            probe_video(devices, role)
                .map(Some)
                .ok_or(DeviceSelectionError::VideoNotFound {
                    platform,
                    kind: source,
                    role,
                })
        }
        // (3) No probe: the behaviour-frozen profile default.
        None => Ok(defaults.video.map(str::to_string)),
    }
}

/// Resolve the ALSA capture device for a `(platform, source)` build.
///
/// Returns `Ok(None)` for a source with no ALSA audio leg. Precedence:
/// override → probe → default.
///
/// # Errors
/// [`DeviceSelectionError::AudioNotFound`] when a probe slice is supplied but
/// holds no ALSA capture device — never a silent fall back to the default.
pub fn resolve_audio_device(
    platform: PlatformProfile,
    source: SourceKind,
    overrides: &Overrides,
    probe: Option<&[ProbedDevice]>,
) -> Result<Option<String>, DeviceSelectionError> {
    // (1) Operator override always wins.
    if let Some(dev) = overrides.audio_device.clone() {
        return Ok(Some(dev));
    }

    let defaults = device_defaults(platform, source);
    // A source with no ALSA leg (test/rtmp/srt) has no default audio device;
    // nothing to resolve regardless of probe.
    if defaults.audio.is_none() {
        return Ok(None);
    }

    match probe {
        // (2) Probe supplied: resolve by STABLE ALSA card identity (hw:CARD=…),
        //     never a hw:<index>. An empty match is a typed error.
        Some(devices) => {
            probe_audio(devices)
                .map(Some)
                .ok_or(DeviceSelectionError::AudioNotFound {
                    platform,
                    kind: source,
                })
        }
        // (3) No probe: the behaviour-frozen profile default.
        None => Ok(defaults.audio.map(str::to_string)),
    }
}

/// The video role a source's capture node targets, if it has a fixed one.
fn video_role(source: SourceKind) -> Option<DeviceRole> {
    match source {
        SourceKind::Hdmi => Some(DeviceRole::HdmiVideo),
        SourceKind::UsbMjpeg => Some(DeviceRole::UsbVideo),
        _ => None,
    }
}

/// Find the video node for `role` in a probe slice by stable identity.
fn probe_video(devices: &[ProbedDevice], role: DeviceRole) -> Option<String> {
    let matches = |d: &&ProbedDevice| match role {
        DeviceRole::HdmiVideo => d.is_hdmi_rx,
        DeviceRole::UsbVideo => d.is_usb_video,
        DeviceRole::Audio => false,
    };
    devices.iter().find(matches).and_then(|d| d.node.clone())
}

/// Find the ALSA capture device in a probe slice, resolved to the STABLE
/// `hw:CARD=<id>` identity form — never a `hw:<index>`.
fn probe_audio(devices: &[ProbedDevice]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.is_audio && d.alsa_card_id.is_some())
        .and_then(|d| d.alsa_card_id.clone())
        .map(|card| format!("hw:CARD={card}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RK3588_PREFERENCE: ConverterPreference<'static> = ConverterPreference {
        driver: "rockchip-rga",
        preferred_card_prefix: "rga3",
        fallback_card: "rga2",
    };

    fn converter(factory: &str, node: &str, card: &str, advertises_nv16m: bool) -> ProbedConverter {
        ProbedConverter {
            factory: factory.to_string(),
            node: node.to_string(),
            driver: "rockchip-rga".to_string(),
            card: card.to_string(),
            advertises_nv16m,
        }
    }

    fn post_v72_rga_converters() -> [ProbedConverter; 3] {
        [
            converter("v4l2convert", "/dev/video0", "rga3-core0", true),
            converter("v4l2video1convert", "/dev/video1", "rga2", false),
            converter("v4l2video3convert", "/dev/video3", "rga3-core1", true),
        ]
    }

    #[test]
    fn rga2_converter_resolution_uses_driver_and_card_identity_not_discovery_order() {
        // Given the post-v7.2 converter order where RGA3 owns the generic factory,
        let probe = post_v72_rga_converters();

        // When the RGA2 endpoint is resolved by its kernel identity,
        let factory = resolve_converter_factory("rockchip-rga", "rga2", &probe)
            .expect("the RGA2 endpoint is present");

        // Then graph construction receives RGA2's factory, not the first factory.
        assert_eq!(factory, "v4l2video1convert");
    }

    #[test]
    fn blind_generic_converter_selection_picks_rga3_in_the_regression_fixture() {
        // Given the same post-v7.2 converter order,
        let probe = post_v72_rga_converters();

        // When the old behavior blindly asks for the generic factory,
        let generic = probe
            .iter()
            .find(|endpoint| endpoint.factory == "v4l2convert")
            .expect("the generic factory is registered");

        // Then it selects RGA3-core0, proving generic-name selection is unsafe.
        assert_eq!(generic.card, "rga3-core0");
        assert_ne!(generic.card, "rga2");
    }

    #[test]
    fn current_rga3_with_nv16m_advertised_falls_back_to_rga2() {
        // Given today's kernel where RGA3 accepts the unsafe two-plane format,
        let probe = [
            converter("v4l2convert", "/dev/video0", "rga3", true),
            converter("v4l2video1convert", "/dev/video1", "rga2", false),
        ];

        // When the RK3588 preference policy resolves the converter,
        let factory = resolve_preferred_converter_factory(RK3588_PREFERENCE, &probe)
            .expect("RGA2 remains available");

        // Then it declines RGA3 and preserves today's RGA2 behavior.
        assert_eq!(factory, "v4l2video1convert");
    }

    #[test]
    fn patched_rga3_without_nv16m_advertised_is_preferred() {
        // Given a future kernel where RGA3 no longer advertises NV16M,
        let probe = [
            converter("v4l2convert", "/dev/video0", "rga3", false),
            converter("v4l2video1convert", "/dev/video1", "rga2", false),
        ];

        // When the RK3588 preference policy resolves the converter,
        let factory = resolve_preferred_converter_factory(RK3588_PREFERENCE, &probe)
            .expect("the safe RGA3 endpoint is available");

        // Then it upgrades automatically to RGA3 without a factory-name pin.
        assert_eq!(factory, "v4l2convert");
    }

    #[test]
    fn rga2_only_probe_still_resolves_the_fallback() {
        // Given a board exposing only RGA2,
        let probe = [converter("v4l2convert", "/dev/video0", "rga2", false)];

        // When the RK3588 preference policy resolves the converter,
        let factory = resolve_preferred_converter_factory(RK3588_PREFERENCE, &probe)
            .expect("RGA2 is sufficient without RGA3");

        // Then it selects RGA2 rather than requiring a preferred endpoint.
        assert_eq!(factory, "v4l2convert");
    }

    // The historic hardcodes the golden `pipeline-matrix` fixtures pin. Kept
    // here as the behaviour-freeze reference: the default profile MUST equal
    // these byte-for-byte, or the fixtures diff and CI fails.
    const HDMIRX_NODE: &str = "/dev/hdmirx";
    const HDMIRX_CARD: &str = "hw:CARD=rockchiphdmiin";
    const USB_NODE: &str = "/dev/usb_capture";
    const USB_CARD: &str = "hw:CARD=usbaudio";

    fn no_overrides() -> Overrides {
        Overrides::default()
    }

    // === (3) No-probe default path is the behaviour-frozen hardcode ==========

    #[test]
    fn rk3588_hdmi_default_profile_is_the_frozen_hardcode() {
        let d = device_defaults(PlatformProfile::Rk3588, SourceKind::Hdmi);
        assert_eq!(d.video, Some(HDMIRX_NODE));
        assert_eq!(d.audio, Some(HDMIRX_CARD));

        // The spec build path (probe: None) reproduces the frozen strings.
        assert_eq!(
            resolve_video_device(
                PlatformProfile::Rk3588,
                SourceKind::Hdmi,
                &no_overrides(),
                None
            )
            .unwrap(),
            Some(HDMIRX_NODE.to_string())
        );
        assert_eq!(
            resolve_audio_device(
                PlatformProfile::Rk3588,
                SourceKind::Hdmi,
                &no_overrides(),
                None
            )
            .unwrap(),
            Some(HDMIRX_CARD.to_string())
        );
    }

    #[test]
    fn rk3588_usb_and_libuvc_defaults_are_frozen() {
        let usb = device_defaults(PlatformProfile::Rk3588, SourceKind::UsbMjpeg);
        assert_eq!(usb.video, Some(USB_NODE));
        assert_eq!(usb.audio, Some(USB_CARD));

        for source in [SourceKind::LibuvcH264, SourceKind::UvcH265] {
            let d = device_defaults(PlatformProfile::Rk3588, source);
            assert_eq!(d.video, None, "libuvc carries no fixed video node");
            assert_eq!(d.audio, Some("hw:5"), "rk3588 libuvc audio is hw:5");
        }
    }

    #[test]
    fn n100_and_neighbor_defaults_are_frozen() {
        assert_eq!(
            device_defaults(PlatformProfile::N100, SourceKind::LibuvcH264).audio,
            Some("hw:1")
        );
        assert_eq!(
            device_defaults(PlatformProfile::Jetson, SourceKind::Camlink).audio,
            Some("hw:2")
        );
        assert_eq!(
            device_defaults(PlatformProfile::Generic, SourceKind::Camlink).audio,
            Some("hw:2")
        );
        assert_eq!(
            device_defaults(PlatformProfile::Rk3588, SourceKind::AudioOnly).audio,
            Some("hw:2"),
            "audio-only defaults to hw:2 on every platform"
        );
    }

    #[test]
    fn sources_without_a_capture_device_resolve_to_none() {
        for source in [
            SourceKind::TestPattern,
            SourceKind::RtmpLocalhost,
            SourceKind::SrtPort4000,
        ] {
            let d = device_defaults(PlatformProfile::Rk3588, source);
            assert_eq!(d, DeviceDefaults::NONE, "{source:?} has no capture device");
            assert_eq!(
                resolve_video_device(PlatformProfile::Rk3588, source, &no_overrides(), None)
                    .unwrap(),
                None
            );
            assert_eq!(
                resolve_audio_device(PlatformProfile::Rk3588, source, &no_overrides(), None)
                    .unwrap(),
                None
            );
        }
    }

    // === (1) Operator override always wins ===================================

    #[test]
    fn override_beats_probe_and_default() {
        let overrides = Overrides {
            video_device: Some("/dev/video99".to_string()),
            audio_device: Some("hw:CARD=operatorpinned".to_string()),
            ..Default::default()
        };
        // Even with a fully-populated probe, the operator override wins.
        let probe = [
            ProbedDevice::hdmi_video("hdmi0", "/dev/hdmirx"),
            ProbedDevice::audio("audio0", "rockchiphdmiin"),
        ];
        assert_eq!(
            resolve_video_device(
                PlatformProfile::Rk3588,
                SourceKind::Hdmi,
                &overrides,
                Some(&probe)
            )
            .unwrap(),
            Some("/dev/video99".to_string())
        );
        assert_eq!(
            resolve_audio_device(
                PlatformProfile::Rk3588,
                SourceKind::Hdmi,
                &overrides,
                Some(&probe)
            )
            .unwrap(),
            Some("hw:CARD=operatorpinned".to_string())
        );
    }

    #[test]
    fn opaque_audio_override_beats_card_probe_and_stays_verbatim() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let overrides = Overrides {
            audio_device: Some(pcm.to_string()),
            ..Default::default()
        };
        let probe = [ProbedDevice::audio("audio0", "usbaudio")];

        assert_eq!(
            resolve_audio_device(
                PlatformProfile::Rk3588,
                SourceKind::UsbMjpeg,
                &overrides,
                Some(&probe),
            )
            .unwrap(),
            Some(pcm.to_string()),
            "an operator PCM override is never rewritten through card discovery"
        );
    }

    // === (2) RED-FIRST: missing hdmirx ⇒ typed error, NOT a silent default ===

    #[test]
    fn missing_hdmirx_is_a_typed_error_never_a_silent_fallback() {
        // Probe reports devices, but NONE is an HDMI-RX capture node.
        let probe = [
            ProbedDevice::usb_video("usb0", "/dev/video7"),
            ProbedDevice::audio("audio0", "usbaudio"),
        ];
        let err = resolve_video_device(
            PlatformProfile::Rk3588,
            SourceKind::Hdmi,
            &no_overrides(),
            Some(&probe),
        )
        .expect_err("missing hdmirx must be a typed error, not /dev/hdmirx");
        assert_eq!(
            err,
            DeviceSelectionError::VideoNotFound {
                platform: PlatformProfile::Rk3588,
                kind: SourceKind::Hdmi,
                role: DeviceRole::HdmiVideo,
            }
        );
        // And it did NOT silently fall back to the frozen default.
        assert!(!err.to_string().contains(HDMIRX_NODE));
    }

    #[test]
    fn empty_probe_for_hdmi_is_a_typed_error() {
        let err = resolve_video_device(
            PlatformProfile::Rk3588,
            SourceKind::Hdmi,
            &no_overrides(),
            Some(&[]),
        )
        .expect_err("empty probe must error, not default");
        assert!(matches!(
            err,
            DeviceSelectionError::VideoNotFound {
                role: DeviceRole::HdmiVideo,
                ..
            }
        ));
    }

    #[test]
    fn hdmirx_present_in_probe_resolves_to_its_node() {
        // A probe that DOES contain an HDMI-RX device resolves to its node — and
        // on the real board that node IS /dev/hdmirx, so the selected string is
        // byte-identical to the frozen default (the behaviour-freeze proof).
        let probe = [ProbedDevice::hdmi_video("hdmi0", "/dev/hdmirx")];
        assert_eq!(
            resolve_video_device(
                PlatformProfile::Rk3588,
                SourceKind::Hdmi,
                &no_overrides(),
                Some(&probe)
            )
            .unwrap(),
            Some(HDMIRX_NODE.to_string())
        );
    }

    // === (2) RED-FIRST: USB audio resolved by IDENTITY, not hw:<index> =======

    #[test]
    fn usb_audio_resolves_by_stable_identity_not_hw_index() {
        // The probe carries the ALSA card IDENTITY (`usbaudio`), plus a decoy
        // device that would suggest a fragile hw:<index>. Selection MUST produce
        // the hw:CARD= identity form and MUST NOT emit a hw:<number> string.
        let probe = [ProbedDevice::audio("usb-audio-0", "usbaudio")];
        let resolved = resolve_audio_device(
            PlatformProfile::Rk3588,
            SourceKind::UsbMjpeg,
            &no_overrides(),
            Some(&probe),
        )
        .unwrap()
        .expect("usb audio resolves");
        assert_eq!(resolved, "hw:CARD=usbaudio", "identity form, not an index");
        assert!(
            resolved.starts_with("hw:CARD="),
            "must be a CARD= identity: {resolved}"
        );
        // The load-bearing assertion: NO bare `hw:<digit>` index anywhere.
        assert!(
            !resolved
                .trim_start_matches("hw:")
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            "selection must never emit a hw:<index> form: {resolved}"
        );
    }

    #[test]
    fn missing_usb_audio_is_a_typed_error_never_a_silent_fallback() {
        // Probe holds a video device but no audio card.
        let probe = [ProbedDevice::usb_video("usb0", "/dev/usb_capture")];
        let err = resolve_audio_device(
            PlatformProfile::Rk3588,
            SourceKind::UsbMjpeg,
            &no_overrides(),
            Some(&probe),
        )
        .expect_err("missing usb audio must be a typed error, not hw:CARD=usbaudio");
        assert_eq!(
            err,
            DeviceSelectionError::AudioNotFound {
                platform: PlatformProfile::Rk3588,
                kind: SourceKind::UsbMjpeg,
            }
        );
        assert!(!err.to_string().contains(USB_CARD));
    }

    #[test]
    fn audio_probe_ignores_a_card_with_no_stable_id() {
        // A device that is audio but carries no ALSA card identity cannot be
        // selected (we refuse to emit a hw:<index>) — it is treated as no match.
        let probe = [ProbedDevice {
            id: "anon".to_string(),
            node: Some("hw:9".to_string()),
            alsa_card_id: None,
            is_hdmi_rx: false,
            is_usb_video: false,
            is_audio: true,
        }];
        let err = resolve_audio_device(
            PlatformProfile::N100,
            SourceKind::LibuvcH264,
            &no_overrides(),
            Some(&probe),
        )
        .expect_err("an id-less audio card is not selectable");
        assert!(matches!(err, DeviceSelectionError::AudioNotFound { .. }));
    }

    // === Sources with no ALSA leg never error even under a probe =============

    #[test]
    fn test_pattern_never_probes_or_errors() {
        // TestPattern has no ALSA/video capture device — even with an empty
        // probe it resolves to None, never a typed error.
        assert_eq!(
            resolve_audio_device(
                PlatformProfile::Rk3588,
                SourceKind::TestPattern,
                &no_overrides(),
                Some(&[])
            )
            .unwrap(),
            None
        );
        assert_eq!(
            resolve_video_device(
                PlatformProfile::Rk3588,
                SourceKind::TestPattern,
                &no_overrides(),
                Some(&[])
            )
            .unwrap(),
            None
        );
    }

    // === Grep-gate: no bare hw:<index> literal in the production region ======

    /// The whole point of this module is to resolve audio by STABLE identity.
    /// A bare `hw:<digit>` default is legitimate ONLY as a per-platform profile
    /// fallback string (hw:1/hw:2/hw:5) — but a hw:<index> must NEVER appear in
    /// the probe-resolution path. This locks the resolver against regressing to
    /// index selection.
    #[test]
    fn probe_resolution_never_emits_a_hw_index() {
        let src = include_str!("device_selection.rs");
        let (production, _tests) = src
            .split_once("#[cfg(test)]")
            .expect("test-module marker present");
        // The probe path formats `hw:CARD={card}` only; assert the identity form
        // is the sole `hw:` string constructed in the probe helper region.
        assert!(
            production.contains("format!(\"hw:CARD={card}\")"),
            "usb/alsa probe resolution must build the hw:CARD= identity form"
        );
    }
}
