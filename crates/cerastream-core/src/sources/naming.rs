//! Stable device identity, transport tags, and real product names for the UI.
//!
//! This module answers three UI-facing questions the raw [`DiscoveredDevice`]
//! label alone cannot: *what is this device really called*, *how is it attached*
//! (USB / HDMI / Bluetooth / onboard), and *which physical device is it* — an
//! identity that survives a reboot or a replug. Todo 20 (the "stop showing
//! generic 'USB Audio', show real names + transport, dedupe" requirement) is the
//! caller.
//!
//! # Why a SEPARATE identity from the display path
//!
//! The wire `input_id` / `device_path` is the enumeration path (`/dev/video0`,
//! `hw:1,0`). That path is **reorder-fragile**: the kernel hands out `videoN`
//! indices in probe order, so unplugging and replugging — or a reboot — can renumber
//! two otherwise-identical devices and silently swap a saved selection onto the
//! wrong one. That reorder is exactly the bug class this module exists to kill.
//! [`stable_identity`] derives a reboot-stable handle from persistent hardware
//! attributes (`vendor:product` + serial, or the physical USB port) — never the
//! device node index — so the same physical device keeps the same identity across
//! re-enumeration and a saved selection binds to the hardware, not the slot.
//!
//! # Contract (mirrors [`crate::graph::device_selection`])
//!
//! Every function here is PURE and hardware-free: it reads only the already-probed
//! fields of a [`DiscoveredDevice`] (the same records the `GstDeviceMonitor`
//! normalizes and [`crate::graph::device_selection::ProbedDevice`] projects for
//! pipeline selection). The caller enumerates real devices; unit tests inject
//! fakes. [`resolve_identities`] is the batch entry point — dedupe needs to see the
//! whole set at once, so it takes a slice and returns one [`DeviceIdentity`] per
//! device, positionally aligned with the input.

use std::collections::HashMap;

use super::device::{DeviceKind, DiscoveredDevice, PlatformHints};

/// How a capture device is physically attached — the transport tag the UI renders
/// next to the product name (e.g. `RØDE NT-USB · USB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A USB-attached capture device (UVC camera, USB audio gadget, HDMI-to-USB
    /// dongle).
    Usb,
    /// The SoC's dedicated HDMI-RX capture port (e.g. the RK3588 `/dev/hdmirx`),
    /// identified by its kernel driver — NOT an HDMI-to-USB dongle, which is `Usb`.
    Hdmi,
    /// A Bluetooth audio source.
    Bluetooth,
    /// An onboard device with no removable transport — a PCI/SoC codec or a
    /// virtual source we positively enumerated but could not tie to USB/HDMI/BT.
    Onboard,
}

impl Transport {
    /// The lowercase wire token (`usb` / `hdmi` / `bluetooth` / `onboard`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Usb => "usb",
            Transport::Hdmi => "hdmi",
            Transport::Bluetooth => "bluetooth",
            Transport::Onboard => "onboard",
        }
    }
}

/// The resolved UI identity for one device: a de-duplicated real product name, the
/// transport tag, and the reboot-stable hardware identity — each independent of the
/// display path and each `None` when the device genuinely exposes nothing better.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// The real product name, de-duplicated with a `#N` suffix when another
    /// enumerated device shares the same raw name (N ordered by
    /// [`stable_identity`], NOT by enumeration order). `None` when no name better
    /// than the generic display label is available — the caller then keeps the
    /// device's own `display_name` as the fallback.
    pub product_name: Option<String>,
    /// How the device is attached, when derivable.
    pub transport: Option<Transport>,
    /// The reboot-stable hardware identity (see [`stable_identity`]).
    pub stable_id: Option<String>,
}

/// Resolve the UI identity of every device in `devices`, de-duplicating identical
/// product names with a stable `#N` suffix.
///
/// The returned vector is positionally aligned with `devices`. The `#N` order is
/// keyed by each device's [`stable_identity`], so re-enumerating the same hardware
/// — or swapping the plug order of two devices — yields the SAME suffix for the
/// SAME physical device, never a suffix that tracks slice position.
#[must_use]
pub fn resolve_identities(devices: &[DiscoveredDevice]) -> Vec<DeviceIdentity> {
    // Per-device raw parts (product name pre-dedupe, transport, stable identity).
    let raw: Vec<(Option<String>, Option<Transport>, Option<String>)> = devices
        .iter()
        .map(|d| (product_name(d), device_transport(d), stable_identity(d)))
        .collect();

    // A raw product name shared by more than one device is de-duplicated.
    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for (name, _, _) in &raw {
        if let Some(name) = name {
            *name_counts.entry(name.as_str()).or_default() += 1;
        }
    }

    // For each duplicated name, rank its devices by stable identity and hand out
    // #1, #2, … in that order — the rank is a property of the hardware, not the
    // enumeration position, so it is invariant under reorder.
    let suffix_by_index = dedupe_suffixes(&raw, &name_counts);

    raw.into_iter()
        .enumerate()
        .map(|(index, (name, transport, stable_id))| DeviceIdentity {
            product_name: name.map(|name| match suffix_by_index.get(&index) {
                Some(suffix) => format!("{name} #{suffix}"),
                None => name,
            }),
            transport,
            stable_id,
        })
        .collect()
}

/// Assign a `#N` suffix to every device whose raw product name is shared, ordered
/// by stable identity. Returns a map from device index to its 1-based suffix;
/// unique-named devices are absent (no suffix).
fn dedupe_suffixes(
    raw: &[(Option<String>, Option<Transport>, Option<String>)],
    name_counts: &HashMap<&str, usize>,
) -> HashMap<usize, usize> {
    // Collect the indices sharing each duplicated name.
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, (name, _, _)) in raw.iter().enumerate() {
        if let Some(name) = name {
            if name_counts.get(name.as_str()).copied().unwrap_or(0) > 1 {
                groups.entry(name.as_str()).or_default().push(index);
            }
        }
    }

    let mut suffixes = HashMap::new();
    for indices in groups.values_mut() {
        // Rank by (stable_id, original index) so a device with a stable identity
        // sorts deterministically; the index tiebreak only decides two devices
        // that expose no stable identity at all (a degenerate, unfixable case).
        indices.sort_by(|&a, &b| raw[a].2.cmp(&raw[b].2).then(a.cmp(&b)));
        for (rank, &index) in indices.iter().enumerate() {
            suffixes.insert(index, rank + 1);
        }
    }
    suffixes
}

/// Derive a device's real product name, or `None` when nothing better than the
/// generic display label is available.
///
/// Prefers, in order: the ALSA card name / long card name for audio, then the
/// GStreamer display name. A candidate that reads as a generic placeholder
/// (`USB Audio`, `Digital`, …) is skipped so the caller falls back to the raw
/// `display_name` rather than surfacing a meaningless label.
#[must_use]
pub fn product_name(device: &DiscoveredDevice) -> Option<String> {
    name_candidates(device)
        .into_iter()
        .map(|c| c.trim().to_string())
        .find(|c| !is_generic_name(c))
}

/// Derive how a device is attached, or `None` when no hint identifies a transport.
#[must_use]
pub fn device_transport(device: &DiscoveredDevice) -> Option<Transport> {
    let hints = &device.platform_hints;
    if driver_marks_hdmi_rx(hints.driver.as_deref()) {
        return Some(Transport::Hdmi);
    }
    if marker_is_bluetooth(hints) {
        return Some(Transport::Bluetooth);
    }
    if marker_is_usb(hints) {
        return Some(Transport::Usb);
    }
    // Positively enumerated but not USB/HDMI/BT ⇒ onboard. A hint-less device
    // stays `None` (unknown) so the UI keeps its own fallback.
    if hints.driver.is_some() || hints.bus.is_some() || hints.api.is_some() {
        return Some(Transport::Onboard);
    }
    None
}

/// Derive a reboot-stable hardware identity, or `None` when the device exposes no
/// persistent attribute to key on.
///
/// Precedence, most-stable first:
///
/// 1. `usb:<vid>:<pid>:<serial>` — a USB/PCI vendor:product plus a hardware serial
///    is fully portable: the same identity in any port, across any reboot.
/// 2. `usb:<vid>:<pid>@<port>` — no serial, so the physical USB port
///    disambiguates. Stable while the device stays in that port (a physical
///    identity, not an enumeration slot).
/// 3. `usb:<vid>:<pid>` — vendor:product only (a lone device of its kind).
/// 4. `serial:` / `card:` / `port:` — no vendor:product (onboard / HDMI-RX / SoC):
///    fall back to the serial, then the ALSA card id, then the bus/port path.
///
/// The device node index (`/dev/videoN`, `hw:<index>`) is NEVER used — that is the
/// reorder-fragile handle this identity replaces.
#[must_use]
pub fn stable_identity(device: &DiscoveredDevice) -> Option<String> {
    let hints = &device.platform_hints;
    let serial = non_empty(device.serial.as_deref());

    if let (Some(vid), Some(pid)) = (
        normalize_hex_id(hints.vendor_id.as_deref()),
        normalize_hex_id(hints.product_id.as_deref()),
    ) {
        let base = format!("usb:{vid}:{pid}");
        if let Some(serial) = serial {
            return Some(format!("{base}:{}", serial.trim()));
        }
        if let Some(port) = usb_port_path(hints) {
            return Some(format!("{base}@{port}"));
        }
        return Some(base);
    }

    if let Some(serial) = serial {
        return Some(format!("serial:{}", serial.trim()));
    }
    if let Some(card) = non_empty(device.alsa_card_id.as_deref()) {
        return Some(format!("card:{}", card.trim()));
    }
    usb_port_path(hints)
        .or_else(|| non_empty(hints.bus.as_deref()).map(str::to_string))
        .map(|port| format!("port:{port}"))
}

/// The `libuvch264src` `index` property value that selects THIS device, or `None`
/// when the device exposes no attribute the element can match on.
///
/// `libuvch264src` does not open a `/dev/videoN` node — it drives the USB device
/// through libuvc, so a v4l2 path means nothing to it. Its `index` property is a
/// device SELECTOR accepting an ordinal (`"0"`), `"vid:pid"`, `"serial:<sn>"`, or
/// `"bus:<bus>:<addr>"`, and it defaults to ordinal `"0"` — **whichever UVC device
/// libuvc happens to enumerate first**, which has nothing to do with the operator's
/// pick. On a board with a second UVC device attached that default silently opens
/// the wrong camera; if that camera exposes no H.264/H.265 format the leg dies
/// `not-negotiated`, and if it does, the operator streams the wrong picture.
///
/// **`vid:pid` is the only form derivable from THIS record**, and that is a
/// measured constraint, not a preference: `DiscoveredDevice::serial` carries
/// GStreamer's udev-style `ID_SERIAL` (`DJI_DJIPocket3_123456789ABCDEF`), whereas
/// libuvc matches the bare USB `iSerialNumber` (`123456789ABCDEF`). Passing the
/// former as `serial:…` is not merely weaker — the element answers
/// `No UVC device matching "serial:DJI_DJIPocket3_123456789ABCDEF"` and the leg
/// fails outright. `bus:<bus>:<addr>` needs libusb's runtime bus/address, which
/// this record never carries (`PlatformHints::bus` holds the physical port path
/// `usb-fc880000.usb-1`, a different namespace).
///
/// KNOWN BOUND: two attached cameras of the SAME model share a `vid:pid`, so on
/// this form alone the element still picks the first of that pair.
///
/// **This function is the LAST-RESORT tier, not the engine's answer.** Both
/// sharper forms are derivable — just not from this record — by reading the
/// device's own USB directory out of `/sys`.
/// [`uvc_selector::resolve_uvc_selector`](super::uvc_selector::resolve_uvc_selector)
/// does that at open time and falls back to this function; the engine calls IT.
/// This one stays pure and hardware-free, which is why it is separate.
#[must_use]
pub fn uvc_device_selector(device: &DiscoveredDevice) -> Option<String> {
    let hints = &device.platform_hints;
    let vid = normalize_hex_id(hints.vendor_id.as_deref())?;
    let pid = normalize_hex_id(hints.product_id.as_deref())?;
    Some(format!("{vid}:{pid}"))
}

/// Product-name candidates in preference order for the device's kind.
fn name_candidates(device: &DiscoveredDevice) -> Vec<String> {
    let mut candidates = Vec::new();
    match device.kind {
        DeviceKind::Audio => {
            // The ALSA card name/id is the human name; the long card name carries
            // the fuller product string ("<product> at <bus>, <speed>").
            if let Some(card) = &device.alsa_card_id {
                candidates.push(card.clone());
            }
            if let Some(longname) = &device.platform_hints.bus {
                candidates.push(alsa_longname_product(longname));
            }
            candidates.push(device.display_name.clone());
        }
        DeviceKind::Video => {
            // For video the v4l2 card name is the display name; the bus is a port
            // path, not a product string, so it is not a name source.
            candidates.push(device.display_name.clone());
        }
    }
    candidates
}

/// Keep the product portion of an ALSA long card name (`"<product> at <bus>, …"`).
fn alsa_longname_product(longname: &str) -> String {
    longname
        .split(" at ")
        .next()
        .unwrap_or(longname)
        .trim()
        .to_string()
}

/// Whether a candidate name is a generic placeholder rather than a real product.
fn is_generic_name(name: &str) -> bool {
    const GENERIC: &[&str] = &[
        "usb audio",
        "usb audio device",
        "usb-audio",
        "usb device",
        "usb capture",
        "usb capture device",
        "audio",
        "digital",
        "digital audio",
        "analog",
        "microphone",
        "default audio device",
        "built-in audio",
        "hd-audio generic",
    ];
    let name = name.trim().to_ascii_lowercase();
    name.is_empty() || GENERIC.contains(&name.as_str())
}

/// Whether a kernel driver marks a SoC HDMI-RX capture device (matches
/// `engine::devices::driver_is_hdmi_rx`).
fn driver_marks_hdmi_rx(driver: Option<&str>) -> bool {
    driver.is_some_and(|d| {
        let d = d.to_ascii_lowercase();
        d.contains("hdmirx") || d.contains("hdmi_rx") || d.contains("rk_hdmi")
    })
}

fn marker_is_bluetooth(hints: &PlatformHints) -> bool {
    [&hints.driver, &hints.api, &hints.bus]
        .into_iter()
        .flatten()
        .any(|h| {
            let h = h.to_ascii_lowercase();
            h.contains("bluetooth") || h.contains("bluez")
        })
}

fn marker_is_usb(hints: &PlatformHints) -> bool {
    let driver = hints
        .driver
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bus = hints
        .bus
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    driver.contains("usb") || driver.contains("uvc") || bus.contains("usb")
}

/// Extract a `usb-…` physical port token from a bus/long-card-name string.
fn usb_port_path(hints: &PlatformHints) -> Option<String> {
    let bus = hints.bus.as_deref()?;
    let start = bus.find("usb-")?;
    let tail = &bus[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || c == ',')
        .unwrap_or(tail.len());
    let token = tail[..end].trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Normalize a USB/PCI hex id (`0x19f7` / `19F7` → `19f7`), dropping an empty one.
pub(super) fn normalize_hex_id(id: Option<&str>) -> Option<String> {
    let id = id?.trim().trim_start_matches("0x").trim_start_matches("0X");
    (!id.is_empty()).then(|| id.to_ascii_lowercase())
}

/// `Some(s)` only when `s` is present and not blank.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A USB audio device with a real ALSA card name, a USB vendor:product, and a
    /// hardware serial — the shape a RØDE microphone enumerates as.
    fn usb_audio(
        card_name: &str,
        vid: &str,
        pid: &str,
        serial: &str,
        port: &str,
    ) -> DiscoveredDevice {
        DiscoveredDevice::new(
            DeviceKind::Audio,
            "USB Audio", // the generic GStreamer display name (the bug)
            Some("hw:1,0".to_string()),
            Some(serial.to_string()),
        )
        .with_alsa_card_id(card_name)
        .with_hints(PlatformHints {
            api: Some("alsa".to_string()),
            driver: Some("snd_usb_audio".to_string()),
            bus: Some(format!("{card_name} at {port}, high speed")),
            vendor_id: Some(vid.to_string()),
            product_id: Some(pid.to_string()),
            object_path: None,
        })
    }

    // === Transport classification ===========================================

    #[test]
    fn transport_is_classified_from_hints() {
        let usb = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        assert_eq!(device_transport(&usb), Some(Transport::Usb));

        let hdmi = DiscoveredDevice::video("HDMI RX", "/dev/hdmirx").with_hints(PlatformHints {
            driver: Some("rk_hdmirx".to_string()),
            ..Default::default()
        });
        assert_eq!(device_transport(&hdmi), Some(Transport::Hdmi));

        let bt = DiscoveredDevice::audio("Headset", "bluealsa:0").with_hints(PlatformHints {
            driver: Some("bluez_input".to_string()),
            ..Default::default()
        });
        assert_eq!(device_transport(&bt), Some(Transport::Bluetooth));

        let onboard = DiscoveredDevice::audio("Analog", "hw:0,0").with_hints(PlatformHints {
            driver: Some("snd_hda_intel".to_string()),
            ..Default::default()
        });
        assert_eq!(device_transport(&onboard), Some(Transport::Onboard));

        // No hints at all ⇒ unknown, never a wrong guess.
        assert_eq!(
            device_transport(&DiscoveredDevice::audio("Mic", "hw:9")),
            None
        );
    }

    // === libuvc device selector =============================================

    /// The DJI Osmo Pocket 3 as the RK3588 board enumerates it: a UVC H.264
    /// camera whose GStreamer `serial` is udev's `ID_SERIAL`, NOT the bare USB
    /// `iSerialNumber` libuvc matches on.
    fn osmo_pocket() -> DiscoveredDevice {
        DiscoveredDevice::new(
            DeviceKind::Video,
            "DJIPocket3: OsmoPocket3",
            Some("/dev/video3".to_string()),
            Some("DJI_DJIPocket3_123456789ABCDEF".to_string()),
        )
        .with_hints(PlatformHints {
            api: Some("v4l2".to_string()),
            driver: Some("uvcvideo".to_string()),
            bus: Some("usb-fc880000.usb-1".to_string()),
            vendor_id: Some("2ca3".to_string()),
            product_id: Some("0023".to_string()),
            object_path: None,
        })
    }

    #[test]
    fn uvc_selector_is_the_vendor_product_pair() {
        assert_eq!(
            uvc_device_selector(&osmo_pocket()).as_deref(),
            Some("2ca3:0023")
        );
    }

    #[test]
    fn uvc_selector_normalizes_hex_case_and_prefix() {
        let device = osmo_pocket().with_hints(PlatformHints {
            vendor_id: Some("0x2CA3".to_string()),
            product_id: Some("0X0023".to_string()),
            ..Default::default()
        });
        assert_eq!(
            uvc_device_selector(&device).as_deref(),
            Some("2ca3:0023"),
            "a 0x-prefixed / upper-case id must produce the same selector"
        );
    }

    #[test]
    fn uvc_selector_is_none_without_a_vendor_product_pair() {
        // Half a pair is not a selector: emitting `2ca3:` would match nothing and
        // fail the leg outright, which is strictly worse than the element default.
        for hints in [
            PlatformHints {
                vendor_id: Some("2ca3".to_string()),
                ..Default::default()
            },
            PlatformHints {
                product_id: Some("0023".to_string()),
                ..Default::default()
            },
            PlatformHints::default(),
        ] {
            assert_eq!(uvc_device_selector(&osmo_pocket().with_hints(hints)), None);
        }
    }

    #[test]
    fn uvc_selector_never_uses_the_gstreamer_serial() {
        // Measured on hardware: libuvc matches the bare USB iSerialNumber, so the
        // udev-style ID_SERIAL GStreamer reports here answers
        // `No UVC device matching "serial:DJI_DJIPocket3_..."` and kills the leg.
        let selector = uvc_device_selector(&osmo_pocket()).expect("selector");
        assert!(
            !selector.contains("serial"),
            "selector must not be a serial: form, got {selector}"
        );
        assert!(
            !selector.contains("DJI_DJIPocket3"),
            "the GStreamer ID_SERIAL must never reach the element, got {selector}"
        );
    }

    #[test]
    fn transport_wire_tokens_are_stable() {
        assert_eq!(Transport::Usb.as_str(), "usb");
        assert_eq!(Transport::Hdmi.as_str(), "hdmi");
        assert_eq!(Transport::Bluetooth.as_str(), "bluetooth");
        assert_eq!(Transport::Onboard.as_str(), "onboard");
    }

    // === Real product name, with the generic fallback preserved =============

    #[test]
    fn product_name_prefers_the_real_card_name_over_the_generic_label() {
        let rode = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        // display_name is the generic "USB Audio"; the real name wins.
        assert_eq!(product_name(&rode).as_deref(), Some("NT-USB"));
    }

    #[test]
    fn product_name_is_none_when_only_generic_metadata_exists() {
        // A cheap dongle whose ALSA card name is itself generic: no real name to
        // surface ⇒ None, so the consumer keeps the display_name fallback (MUST-NOT
        // drop the generic fallback).
        let generic = DiscoveredDevice::new(
            DeviceKind::Audio,
            "USB Audio",
            Some("hw:2,0".to_string()),
            None,
        )
        .with_alsa_card_id("USB Audio");
        assert_eq!(product_name(&generic), None);
    }

    #[test]
    fn product_name_keeps_a_real_video_display_name() {
        let cam = DiscoveredDevice::video("Cam Link 4K", "/dev/video0");
        assert_eq!(product_name(&cam).as_deref(), Some("Cam Link 4K"));
    }

    // === (i) identical-device dedupe ========================================

    #[test]
    fn identical_devices_get_distinct_stable_labels() {
        // Two of the SAME microphone model (same product name) but distinct
        // hardware serials. Dedupe must give them DISTINCT labels.
        let a = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        let b = usb_audio("NT-USB", "19f7", "0003", "SN-B", "usb-xhci-hcd.0-1.3");

        let ids = resolve_identities(&[a, b]);
        assert_eq!(ids[0].product_name.as_deref(), Some("NT-USB #1"));
        assert_eq!(ids[1].product_name.as_deref(), Some("NT-USB #2"));
        assert_ne!(ids[0].product_name, ids[1].product_name);
        // And the two carry distinct stable identities keyed on the serial.
        assert_eq!(ids[0].stable_id.as_deref(), Some("usb:19f7:0003:SN-A"));
        assert_eq!(ids[1].stable_id.as_deref(), Some("usb:19f7:0003:SN-B"));
    }

    #[test]
    fn identical_devices_without_serials_dedupe_by_physical_port() {
        // Same model, NO serial: the physical USB port disambiguates both the
        // stable identity and the dedupe order.
        let a = DiscoveredDevice::new(DeviceKind::Audio, "USB Audio", Some("hw:1,0".into()), None)
            .with_alsa_card_id("NT-USB")
            .with_hints(PlatformHints {
                driver: Some("snd_usb_audio".into()),
                bus: Some("NT-USB at usb-xhci-hcd.0-1.2, high speed".into()),
                vendor_id: Some("19f7".into()),
                product_id: Some("0003".into()),
                ..Default::default()
            });
        let b = DiscoveredDevice::new(DeviceKind::Audio, "USB Audio", Some("hw:2,0".into()), None)
            .with_alsa_card_id("NT-USB")
            .with_hints(PlatformHints {
                driver: Some("snd_usb_audio".into()),
                bus: Some("NT-USB at usb-xhci-hcd.0-1.4, high speed".into()),
                vendor_id: Some("19f7".into()),
                product_id: Some("0003".into()),
                ..Default::default()
            });

        let ids = resolve_identities(&[a, b]);
        assert_eq!(
            ids[0].stable_id.as_deref(),
            Some("usb:19f7:0003@usb-xhci-hcd.0-1.2")
        );
        assert_eq!(
            ids[1].stable_id.as_deref(),
            Some("usb:19f7:0003@usb-xhci-hcd.0-1.4")
        );
        assert_ne!(ids[0].product_name, ids[1].product_name);
    }

    // === (ii) reboot-stable identity ========================================

    #[test]
    fn same_physical_device_keeps_identity_across_reenumeration() {
        // The SAME device (same vendor:product:serial) enumerated on two boots,
        // where the kernel handed it a DIFFERENT node/path the second time. The
        // stable identity must be identical — it keys on hardware, not the path.
        let boot1 = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        let mut boot2 = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        boot2.path = Some("hw:3,0".to_string()); // renumbered across reboot
        boot2.id = "hw:3,0".to_string();

        assert_ne!(
            boot1.path, boot2.path,
            "precondition: the node path changed"
        );
        assert_eq!(
            stable_identity(&boot1),
            stable_identity(&boot2),
            "the same hardware must keep one identity across re-enumeration"
        );
        assert_eq!(
            stable_identity(&boot1).as_deref(),
            Some("usb:19f7:0003:SN-A")
        );
    }

    // === (iii) plug-order permutation =======================================

    #[test]
    fn swapping_plug_order_preserves_each_devices_identity() {
        let a = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        let b = usb_audio("NT-USB", "19f7", "0003", "SN-B", "usb-xhci-hcd.0-1.3");

        let forward = resolve_identities(&[a.clone(), b.clone()]);
        let reversed = resolve_identities(&[b, a]); // plug order swapped

        // Device A (serial SN-A) keeps ITS identity and ITS #1 suffix regardless of
        // enumeration position; device B likewise keeps #2. The suffix tracks the
        // hardware (serial order), never the slice index.
        let a_forward = &forward[0];
        let a_reversed = &reversed[1];
        assert_eq!(a_forward.stable_id.as_deref(), Some("usb:19f7:0003:SN-A"));
        assert_eq!(a_reversed.stable_id, a_forward.stable_id);
        assert_eq!(a_reversed.product_name, a_forward.product_name);
        assert_eq!(a_forward.product_name.as_deref(), Some("NT-USB #1"));

        let b_forward = &forward[1];
        let b_reversed = &reversed[0];
        assert_eq!(b_reversed.stable_id, b_forward.stable_id);
        assert_eq!(b_reversed.product_name, b_forward.product_name);
        assert_eq!(b_forward.product_name.as_deref(), Some("NT-USB #2"));
    }

    #[test]
    fn unique_names_carry_no_dedupe_suffix() {
        let mic = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        let cam = DiscoveredDevice::video("Cam Link 4K", "/dev/video0");
        let ids = resolve_identities(&[mic, cam]);
        assert_eq!(ids[0].product_name.as_deref(), Some("NT-USB"));
        assert_eq!(ids[1].product_name.as_deref(), Some("Cam Link 4K"));
    }

    #[test]
    fn stable_identity_never_uses_the_device_node_index() {
        // The whole point: an identity must not be derived from /dev/videoN or a
        // hw:<index>. A device with a USB vendor:product+serial keys on those.
        let dev = usb_audio("NT-USB", "19f7", "0003", "SN-A", "usb-xhci-hcd.0-1.2");
        let id = stable_identity(&dev).unwrap();
        assert!(
            !id.contains("hw:1,0"),
            "identity must not embed the node path: {id}"
        );
        assert!(id.starts_with("usb:"), "identity keys on hardware: {id}");
    }
}
