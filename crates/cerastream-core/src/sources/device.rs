//! Typed, platform-neutral device records.
//!
//! [`DiscoveredDevice`] is the normalized form every `GstDeviceMonitor` device is
//! mapped into by [`crate::sources::monitor`] — independent of which GStreamer
//! provider (PipeWire, v4l2 gudev, ALSA) surfaced it. These types carry no
//! GStreamer dependency so the registry state machine and its tests stay
//! hermetic.
//!
//! The `id` is the stable de-duplication key: PipeWire and the raw v4l2 gudev
//! provider both expose the same physical capture node (one keyed by
//! `api.v4l2.path`, the other by `device.path`), so collapsing on the device
//! path — not the ephemeral PipeWire `object.serial` — is what prevents one
//! camera appearing twice when `set_show_all_devices(true)` is on.

/// Whether a discovered device is a video or an audio capture source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DeviceKind {
    /// `Video/Source` — camera, HDMI/SDI capture, UVC.
    Video,
    /// `Audio/Source` — microphone / line-in / HDMI audio capture.
    Audio,
}

impl DeviceKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::Video => "video",
            DeviceKind::Audio => "audio",
        }
    }
}

/// One media format a device advertises: a media type plus the dimensions and
/// frame rates it exposes for that type. The raw, per-structure form a caps is
/// flattened into before being summarized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsEntry {
    /// GStreamer media type, e.g. `video/x-raw`, `image/jpeg`, `video/x-h264`.
    pub media_type: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// `framerate=N/D` fraction strings advertised for this structure.
    pub framerates: Vec<String>,
}

impl CapsEntry {
    #[must_use]
    pub fn new(media_type: &str) -> Self {
        Self {
            media_type: media_type.to_string(),
            width: None,
            height: None,
            framerates: Vec::new(),
        }
    }

    #[must_use]
    pub fn dims(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }

    #[must_use]
    pub fn framerate(mut self, fraction: &str) -> Self {
        self.framerates.push(fraction.to_string());
        self
    }
}

/// Per-structure facts lost in the scalar projection used by list-devices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapsDetail {
    pub widths: Vec<u32>,
    /// A scalar dimension is the upper bound, not the only size.
    pub dimension_range: bool,
    pub rate_range: bool,
    /// Some collection members could not be represented as scalar rates.
    pub partial_rates: bool,
}

/// The probed capability summary for a device: the distinct media types,
/// resolutions, and frame rates it supports, de-duplicated and ordered so two
/// devices with the same capabilities compare equal regardless of caps order.
///
/// Resolutions are sorted largest-area first (the order a UI lists them);
/// frame rates are sorted highest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapsSummary {
    pub media_types: Vec<String>,
    pub resolutions: Vec<(u32, u32)>,
    pub framerates: Vec<String>,
}

impl CapsSummary {
    /// Fold a flattened caps (one [`CapsEntry`] per structure) into the summary.
    #[must_use]
    pub fn from_entries(entries: &[CapsEntry]) -> Self {
        let mut media_types: Vec<String> = Vec::new();
        let mut resolutions: Vec<(u32, u32)> = Vec::new();
        let mut framerates: Vec<String> = Vec::new();

        for e in entries {
            if !media_types.contains(&e.media_type) {
                media_types.push(e.media_type.clone());
            }
            if let (Some(w), Some(h)) = (e.width, e.height) {
                if !resolutions.contains(&(w, h)) {
                    resolutions.push((w, h));
                }
            }
            for fr in &e.framerates {
                if !framerates.contains(fr) {
                    framerates.push(fr.clone());
                }
            }
        }

        media_types.sort();
        resolutions.sort_by_key(|&(w, h)| std::cmp::Reverse((w * h, w)));
        framerates.sort_by(|a, b| fraction_value(b).total_cmp(&fraction_value(a)));

        Self {
            media_types,
            resolutions,
            framerates,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.media_types.is_empty() && self.resolutions.is_empty() && self.framerates.is_empty()
    }

    /// A one-line digest for evidence/logs, e.g.
    /// `video/x-raw,image/jpeg | 1920x1080,1280x720 | 60/1,30/1`.
    #[must_use]
    pub fn digest(&self) -> String {
        let res: Vec<String> = self
            .resolutions
            .iter()
            .map(|(w, h)| format!("{w}x{h}"))
            .collect();
        format!(
            "{} | {} | {}",
            self.media_types.join(","),
            res.join(","),
            self.framerates.join(",")
        )
    }
}

/// Parse a `N/D` fraction into an `f64` for ordering. A malformed value sorts
/// last (as `0.0`).
fn fraction_value(fraction: &str) -> f64 {
    match fraction.split_once('/') {
        Some((n, d)) => {
            let n: f64 = n.trim().parse().unwrap_or(0.0);
            let d: f64 = d.trim().parse().unwrap_or(0.0);
            if d == 0.0 {
                0.0
            } else {
                n / d
            }
        }
        None => fraction.trim().parse().unwrap_or(0.0),
    }
}

/// Provider-sourced hints the HAL and graph builder use to pick the right source
/// element and platform path. Best-effort: any field may be absent depending on
/// which provider surfaced the device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformHints {
    /// Device API: `v4l2`, `alsa`, `pipewire`.
    pub api: Option<String>,
    /// Kernel driver, e.g. `uvcvideo`, `snd_usb_audio`.
    pub driver: Option<String>,
    /// Physical bus path, e.g. `usb-0000:00:14.0-2`.
    pub bus: Option<String>,
    /// USB/PCI vendor id (`0x19f7`).
    pub vendor_id: Option<String>,
    /// USB/PCI product id (`0x0080`).
    pub product_id: Option<String>,
    /// GStreamer provider object path, e.g. `v4l2:/dev/video0`.
    pub object_path: Option<String>,
}

/// A capture device normalized from a `GstDevice`.
///
/// `id` is the de-duplication key (device path preferred, then hardware serial,
/// then provider object path / display name). The registry maps on `id`, so the
/// same physical device surfaced by two providers collapses to one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub id: String,
    pub kind: DeviceKind,
    pub display_name: String,
    /// Device node / ALSA path (`/dev/video0`, `front:4`) when known.
    pub path: Option<String>,
    /// Hardware serial when the provider exposes a stable one.
    pub serial: Option<String>,
    pub caps_summary: CapsSummary,
    /// The raw per-structure probed modes, one [`CapsEntry`] per advertised
    /// media type (= one v4l2 `VIDIOC_ENUM_FMT` format). Kept ungrouped so the
    /// IPC layer can emit the true per-mode `{width, height, framerate,
    /// media_type}` cross-product `list-devices` reports, which the
    /// resolution/framerate-collapsing [`caps_summary`](Self::caps_summary)
    /// cannot reconstruct. Empty when the device advertised no probeable caps.
    pub caps_entries: Vec<CapsEntry>,
    /// Indexed by position in `caps_entries`, never projected onto IPC.
    pub caps_details: std::collections::BTreeMap<usize, CapsDetail>,
    pub dv_timings: Option<super::dv_timings::DvProbe>,
    pub platform_hints: PlatformHints,
    /// ALSA card id for audio devices only, carried through to the IPC
    /// `CaptureDevice`; `None` on video devices. Distinct from `display_name`.
    pub alsa_card_id: Option<String>,
    /// Which single PHYSICAL device this personality belongs to — see
    /// [`physical_group`](super::physical_group), which owns the whole contract.
    /// Resolved ONCE at discovery and CACHED here, because a camera held open
    /// through libuvc has no v4l2 node left to re-derive it from.
    pub physical_group_id: Option<String>,
    /// The USB serial behind [`physical_group_id`](Self::physical_group_id),
    /// DIAGNOSTIC ONLY — never matched or selected on. Distinct from
    /// [`serial`](Self::serial), GStreamer's udev-style `ID_SERIAL`.
    pub hardware_serial: Option<String>,
    /// Udev's cached serial hint, not the raw serial projected onto IPC.
    pub portable_serial: Option<String>,
    /// Verified whole USB attachment, never projected onto IPC.
    pub usb_attachment: Option<super::usb_attachment::UsbAttachment>,
    /// The device address the provider advertises for this node
    /// ([`props::device_address`](super::props)), carried verbatim. The engine
    /// never parses it, never classifies a device by it, and never selects on
    /// it — it is surfaced for a consumer that owns the address space.
    pub device_address: Option<String>,
    /// Live PipeWire-node identity for translating the persisted ALSA-card
    /// vocabulary at open time. Internal discovery metadata only; never projected
    /// onto the `list-devices` wire shape.
    pub pipewire_node: Option<super::pw_identity::PipeWireNodeIdentity>,
}

impl DiscoveredDevice {
    /// Construct a record, deriving `id` from `path`, else `serial`, else
    /// `display_name`. Used by the monitor and by tests.
    #[must_use]
    pub fn new(
        kind: DeviceKind,
        display_name: &str,
        path: Option<String>,
        serial: Option<String>,
    ) -> Self {
        let id = path
            .clone()
            .or_else(|| serial.clone())
            .unwrap_or_else(|| display_name.to_string());
        Self {
            id,
            kind,
            display_name: display_name.to_string(),
            path,
            serial,
            caps_summary: CapsSummary::default(),
            caps_entries: Vec::new(),
            caps_details: Default::default(),
            dv_timings: None,
            platform_hints: PlatformHints::default(),
            alsa_card_id: None,
            physical_group_id: None,
            hardware_serial: None,
            portable_serial: None,
            usb_attachment: None,
            device_address: None,
            pipewire_node: None,
        }
    }

    /// A video device on `path` (test convenience).
    #[must_use]
    pub fn video(display_name: &str, path: &str) -> Self {
        Self::new(
            DeviceKind::Video,
            display_name,
            Some(path.to_string()),
            None,
        )
    }

    /// An audio device on `path` (test convenience).
    #[must_use]
    pub fn audio(display_name: &str, path: &str) -> Self {
        Self::new(
            DeviceKind::Audio,
            display_name,
            Some(path.to_string()),
            None,
        )
    }

    #[must_use]
    pub fn with_caps(mut self, caps_summary: CapsSummary) -> Self {
        self.caps_summary = caps_summary;
        self
    }

    /// Attach the raw per-structure probed modes and derive the flattened
    /// [`CapsSummary`] from them in one step, keeping both consistent. This is
    /// the "device with probed caps" builder — the monitor and tests use it so a
    /// device always carries both the per-mode entries (for the wire caps list)
    /// and the summary (for format-family classification).
    #[must_use]
    pub fn with_caps_entries(mut self, caps_entries: Vec<CapsEntry>) -> Self {
        self.caps_summary = CapsSummary::from_entries(&caps_entries);
        self.caps_entries = caps_entries;
        self.caps_details.clear();
        self
    }

    #[must_use]
    pub fn with_hints(mut self, hints: PlatformHints) -> Self {
        self.platform_hints = hints;
        self
    }

    #[must_use]
    pub fn with_id(mut self, id: &str) -> Self {
        self.id = id.to_string();
        self
    }

    #[must_use]
    pub fn with_alsa_card_id(mut self, alsa_card_id: &str) -> Self {
        self.alsa_card_id = Some(alsa_card_id.to_string());
        self
    }

    #[must_use]
    pub fn with_physical_group_id(mut self, physical_group_id: &str) -> Self {
        self.physical_group_id = Some(physical_group_id.to_string());
        self
    }

    #[must_use]
    pub fn with_device_address(mut self, device_address: &str) -> Self {
        self.device_address = Some(device_address.to_string());
        self
    }

    #[must_use]
    pub fn with_pipewire_node(
        mut self,
        pipewire_node: super::pw_identity::PipeWireNodeIdentity,
    ) -> Self {
        self.pipewire_node = Some(pipewire_node);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_prefers_path_then_serial_then_name() {
        let by_path = DiscoveredDevice::new(
            DeviceKind::Video,
            "Cam",
            Some("/dev/video0".into()),
            Some("SN123".into()),
        );
        assert_eq!(by_path.id, "/dev/video0");

        let by_serial = DiscoveredDevice::new(DeviceKind::Video, "Cam", None, Some("SN123".into()));
        assert_eq!(by_serial.id, "SN123");

        let by_name = DiscoveredDevice::new(DeviceKind::Audio, "Mic", None, None);
        assert_eq!(by_name.id, "Mic");
    }

    #[test]
    fn caps_summary_dedupes_orders_and_keeps_media_types() {
        let entries = vec![
            CapsEntry::new("video/x-raw")
                .dims(1280, 720)
                .framerate("30/1"),
            CapsEntry::new("video/x-raw")
                .dims(1920, 1080)
                .framerate("60/1")
                .framerate("30/1"),
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("60/1"),
        ];
        let s = CapsSummary::from_entries(&entries);

        assert_eq!(s.media_types, vec!["image/jpeg", "video/x-raw"]);
        // Largest area first, each resolution once.
        assert_eq!(s.resolutions, vec![(1920, 1080), (1280, 720)]);
        // Highest frame rate first, de-duplicated.
        assert_eq!(s.framerates, vec!["60/1", "30/1"]);
        assert!(!s.is_empty());
    }

    #[test]
    fn fraction_ordering_handles_ntsc_fraction() {
        let entries = vec![CapsEntry::new("video/x-raw")
            .dims(1920, 1080)
            .framerate("7013/234")
            .framerate("60/1")];
        let s = CapsSummary::from_entries(&entries);
        assert_eq!(s.framerates, vec!["60/1", "7013/234"]);
    }

    #[test]
    fn alsa_card_id_and_display_name_are_independent_fields() {
        let dev = DiscoveredDevice::audio("USB Audio Device", "hw:1,0").with_alsa_card_id("Device");
        assert_eq!(dev.display_name, "USB Audio Device");
        assert_eq!(dev.alsa_card_id.as_deref(), Some("Device"));
        assert_ne!(
            Some(dev.display_name.as_str()),
            dev.alsa_card_id.as_deref(),
            "alsa_card_id is not derived from display_name"
        );

        let video = DiscoveredDevice::video("Cam Link 4K", "/dev/video0");
        assert_eq!(
            video.alsa_card_id, None,
            "video devices carry no alsa_card_id"
        );
    }
}
