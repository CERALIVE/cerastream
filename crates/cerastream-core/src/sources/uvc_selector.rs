//! Which PHYSICAL unit `libuvch264src` opens — resolved fresh at every open.
//!
//! [`naming::uvc_device_selector`](super::naming::uvc_device_selector) answers
//! this with `vid:pid`, which is ambiguous for two cameras of the same model:
//! the element takes the first of that pair and the operator streams a camera
//! they did not pick. This module narrows the answer to ONE unit by reading the
//! facts the element can actually match on out of the device's own USB
//! directory, and it re-reads them on every open of a record without a verified
//! attachment.
//!
//! # A unit discovery verified keeps its own route
//!
//! Discovery records the USB attachment it verified for a camera
//! ([`UsbAttachment`](super::usb_attachment::UsbAttachment): port, bus, address
//! and sysfs device object). Such a record resolves to that unit's exact
//! `bus:<bus>:<address>` for every open, even while its serial is unique. One
//! resolution serves more than one open: a Start probes the camera, then opens it
//! again once the transport has connected. The element matches `serial:` by FIRST
//! match, so a unit with the same serial plugged in between and enumerated first
//! would take that second open while the status names the probed one. This module
//! does not read `/sys` again for such a record: it names the address discovery
//! recorded. Whether that unit, of the model the record names, still stands there
//! is the caller's check before every open ([`attachment_stands`]); the engine
//! refuses a moved camera until discovery lists it again, never
//! reopening it by another match. The tiers below remain for a record without one.
//!
//! # The three tiers, and why they are in this order
//!
//! 1. **`serial:<sn>`** — the bare USB `iSerialNumber`, which is what
//!    `libuvc` compares against (`desc->serialNumber`). Survives a replug into
//!    any port. Used ONLY when the serial is both PLAUSIBLE and provably UNIQUE
//!    in the current enumeration; see below.
//! 2. **`bus:<busnum>:<devnum>`** — libusb's runtime address, matched by
//!    `uvc_get_bus_number()` / `uvc_get_device_address()`. Names exactly one
//!    unit, but the kernel re-assigns `devnum` on every enumeration, so it is
//!    valid only for the open it was resolved for.
//! 3. **`vid:pid`** — the previous behavior, kept as the last resort for a
//!    device whose USB directory we could not walk or verify.
//!
//! `DiscoveredDevice`'s own fields cannot produce tiers 1 or 2: `serial` is
//! GStreamer's udev-style `ID_SERIAL` (`DJI_DJIPocket3_123456789ABCDEF`), which
//! libuvc never matches, and `PlatformHints::bus` is a physical port path
//! (`usb-fc880000.usb-1`), not a libusb bus/address. Both come from the sysfs
//! walk instead.
//!
//! # Why a plausible serial must ALSO be proven unique
//!
//! Vendors ship placeholder and duplicated serials as routine (ADR-0008 §4).
//! Two measured cases from the shipping board:
//!
//!   * the DJI Osmo Pocket 3 reports `123456789ABCDEF` — a vendor placeholder
//!     identical on every unit, and an ASCII run, which [`is_plausible_serial`]
//!     rejects without needing a per-vendor table;
//!   * root hubs `usb1` and `usb2` BOTH report `xhci-hcd.12.auto` (board
//!     `192.168.78.131`, 2026-07-31). That string passes every plausibility
//!     heuristic and is still shared by two devices.
//!
//! The second case is why plausibility alone is not enough and the uniqueness
//! scan exists: a serial is used only when exactly ONE USB device in the live
//! enumeration reports it. Two devices presenting the same plausible serial
//! disqualifies it for BOTH — neither can be named unambiguously by it.
//! Unprovable uniqueness (an unreadable enumeration) is treated as not unique,
//! so the tier is never taken on faith.
//!
//! # Why nothing here is cached
//!
//! `busnum`/`devnum` are re-assigned by the kernel on every enumeration, so a
//! cached address silently names a DIFFERENT unit after a replug — the exact
//! defect this module exists to prevent. Resolution therefore runs at every
//! open, off the live `/sys`, and no result is written back to
//! [`DiscoveredDevice`]. This is the opposite of
//! [`physical_group`](super::physical_group), whose key is cached BECAUSE it is
//! a topology fact that survives re-enumeration. A verified attachment is
//! discovery's record, not a cached answer: its address is opened only once the
//! caller has checked that the same device object still stands at its port.
//!
//! # Relationship to the persisted identity (unchanged)
//!
//! `stable_identity` and `physical_group_id` are untouched. This is a transient
//! engine→element handoff, computed and discarded per open; ADR-0008 §4's rule
//! that the serial never enters the GROUP KEY is unaffected, and no serial is
//! persisted anywhere by this module.

use std::path::{Path, PathBuf};

use super::device::DiscoveredDevice;
use super::naming::{normalize_hex_id, uvc_device_selector};
use super::physical_group::{cached_usb_serial, usb_device_dir_under_root};

/// Shortest serial that can carry an identity; below this it is vendor filler.
const MIN_SERIAL_LEN: usize = 4;

/// Serial strings that are placeholders by convention rather than by shape.
const PLACEHOLDER_SERIALS: &[&str] = &["serial", "none", "null", "n/a", "unknown", "default"];

/// The `libuvch264src` `index` selector naming `device`, resolved against the
/// `/sys` mounted at `root` (`/` on a device), or `None` when the device exposes
/// nothing the element can match.
///
/// Call this at OPEN time, once per open. The answer embeds the current USB
/// address and is invalid after the next re-enumeration. A record with a verified
/// `usb_attachment` resolves to the address discovery recorded without reading
/// `root`: check [`attachment_stands`] before opening it.
#[must_use]
pub fn resolve_uvc_selector(root: &Path, device: &DiscoveredDevice) -> Option<String> {
    let selector = resolve_under_root(root, device);
    // The tier actually taken is the only field evidence of WHICH unit was
    // opened; without it a mis-open is indistinguishable from a bad camera.
    crate::jlog!(
        Info,
        "uvc selector for {}: {}",
        device.id,
        selector.as_deref().unwrap_or("<none — element default>")
    );
    selector
}

pub(super) fn usb_port_dir(root: &Path, group: &str) -> Option<PathBuf> {
    let port = group.strip_prefix("usb:")?;
    if !port.contains('-')
        || !port
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'.'))
    {
        return None;
    }
    root.join("sys/bus/usb/devices")
        .join(port)
        .canonicalize()
        .ok()
}

/// [`resolve_uvc_selector`] with an injectable filesystem root — the seam a
/// synthetic sysfs tree drives in unit tests with no capture hardware present.
#[must_use]
pub(super) fn resolve_under_root(root: &Path, device: &DiscoveredDevice) -> Option<String> {
    if let Some(attachment) = &device.usb_attachment {
        return Some(attachment.selector());
    }
    let vendor_product = uvc_device_selector(device);
    let Some(usb_dir) = verified_usb_dir(root, device, vendor_product.as_deref()) else {
        return vendor_product;
    };
    unique_plausible_serial(root, &usb_dir)
        .map(|serial| format!("serial:{serial}"))
        .or_else(|| usb_address(&usb_dir))
        .or(vendor_product)
}

/// The device's USB directory, but ONLY when the hardware standing there is the
/// hardware the record describes.
///
/// The port discovery recorded comes first. It stays while the camera is plugged
/// in, but every open through libuvc takes the node away, and the close gives the
/// camera the lowest free number back. The node this record names is then gone, or
/// is now that of another camera of the same model.
///
/// A `/dev/videoN` index is reorder-fragile: between the enumeration that
/// produced this record and this open, the node can have been renumbered onto
/// DIFFERENT hardware. The walk would then land on the wrong unit and every
/// fact read from it would name the wrong camera — with an address precise
/// enough that the element opens it without complaint. Re-reading `idVendor` /
/// `idProduct` off the directory we landed on and requiring them to match the
/// record turns that silent mis-open into a fallback.
fn verified_usb_dir(
    root: &Path,
    device: &DiscoveredDevice,
    vendor_product: Option<&str>,
) -> Option<PathBuf> {
    let expected = vendor_product?;
    let described = |usb_dir: &PathBuf| describes(usb_dir, expected);
    device
        .physical_group_id
        .as_deref()
        .and_then(|port| usb_port_dir(root, port))
        .filter(described)
        .or_else(|| usb_device_dir_under_root(root, device).filter(described))
}

/// Whether the USB device at `usb_dir` reports the `vid:pid` a record names.
fn describes(usb_dir: &Path, expected: &str) -> bool {
    let id = |attr| normalize_hex_id(read_attr(usb_dir, attr).as_deref());
    matches!((id("idVendor"), id("idProduct")), (Some(vid), Some(pid)) if format!("{vid}:{pid}") == expected)
}

/// Whether the USB attachment discovery verified for `device` still stands at its
/// port ([`UsbAttachment::stands`](super::usb_attachment::UsbAttachment::stands)),
/// with the model the record names standing there. A unit reporting another
/// `idVendor`/`idProduct` is not this camera, whatever its route; a record naming
/// no model is judged by its attachment alone. Check it before every open of the
/// address [`resolve_uvc_selector`] names for an attached record.
#[must_use]
pub fn attachment_stands(root: &Path, device: &DiscoveredDevice) -> bool {
    let Some(attachment) = &device.usb_attachment else {
        return false;
    };
    attachment.stands(root)
        && (uvc_device_selector(device).is_none() || model_at_port(root, device).is_some())
}

/// Whether `device` is still plugged in, as far as its USB port tells: a camera of its
/// model is there, and udev knows no other serial for it. Unlike [`attachment_stands`] this
/// holds once it has re-enumerated, so it never says that the address of the record may be
/// opened.
#[must_use]
pub fn still_plugged_in(root: &Path, device: &DiscoveredDevice) -> bool {
    model_at_port(root, device).is_some_and(|dir| {
        let there = cached_usb_serial(root, &dir).ok().flatten();
        let own = device.portable_serial.as_ref();
        own.zip(there.as_ref())
            .is_none_or(|(own, there)| own == there)
    })
}

/// The unit at `device`'s USB port, if it is of its model.
fn model_at_port(root: &Path, device: &DiscoveredDevice) -> Option<PathBuf> {
    let port = &device.usb_attachment.as_ref()?.port;
    let model = uvc_device_selector(device)?;
    usb_port_dir(root, port).filter(|dir| describes(dir, &model))
}

/// The USB `serial` of `usb_dir`, but only when it is plausible AND no other
/// USB device in the live enumeration reports the same string.
///
/// Unprovable uniqueness counts as NOT unique: an unreadable enumeration index
/// yields no proof, and this tier is never taken on faith.
fn unique_plausible_serial(root: &Path, usb_dir: &Path) -> Option<String> {
    // Only the final sysfs newline is not part of the USB descriptor.
    let mut serial = std::fs::read_to_string(usb_dir.join("serial")).ok()?;
    if serial.ends_with('\n') {
        serial.pop();
    }
    if serial.trim() != serial || !is_plausible_serial(&serial) {
        return None;
    }
    (count_devices_reporting(root, &serial) == 1).then_some(serial)
}

/// How many USB devices in `/sys/bus/usb/devices` report `serial`.
///
/// The flat index lists interface directories alongside device directories;
/// interfaces carry no `serial`, so they contribute nothing and need no
/// filtering.
fn count_devices_reporting(root: &Path, serial: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(root.join("sys/bus/usb/devices")) else {
        return 0;
    };
    // Keep counting trimmed collisions: a padded peer must not promote a
    // working bus selector on an unpadded camera to a serial selector.
    entries
        .flatten()
        .filter(|entry| read_attr(&entry.path(), "serial").as_deref() == Some(serial))
        .count()
}

/// `bus:<busnum>:<devnum>` from the CURRENT enumeration, or `None` when either
/// attribute is outside the decimal 0..255 the element's parser accepts —
/// a malformed selector fails `start()` outright, which is worse than the
/// vendor:product fallback.
fn usb_address(usb_dir: &Path) -> Option<String> {
    let bus = read_attr(usb_dir, "busnum")?.parse::<u8>().ok()?;
    let address = read_attr(usb_dir, "devnum")?.parse::<u8>().ok()?;
    Some(format!("bus:{bus}:{address}"))
}

/// A sysfs attribute's trimmed contents, absent when missing or blank.
fn read_attr(dir: &Path, attr: &str) -> Option<String> {
    let value = std::fs::read_to_string(dir.join(attr)).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Whether a serial carries identity at all, judged by SHAPE — no vendor table.
///
/// Rejects the filler vendors actually ship: too short to mean anything, a
/// single repeated character (`00000000`), a monotonic ASCII run
/// (`123456789ABCDEF`, the measured DJI placeholder), a conventional stand-in
/// word, and anything not printable ASCII (libuvc compares C strings byte for
/// byte, so a serial we cannot reproduce exactly is unusable regardless).
#[must_use]
pub fn is_plausible_serial(serial: &str) -> bool {
    let serial = serial.trim();
    if serial.len() < MIN_SERIAL_LEN {
        return false;
    }
    if !serial
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
    {
        return false;
    }
    if PLACEHOLDER_SERIALS.contains(&serial.to_ascii_lowercase().as_str()) {
        return false;
    }
    !is_uniform_run(serial) && !is_monotonic_run(serial)
}

/// Every byte identical (`0000`, `AAAAAA`).
fn is_uniform_run(serial: &str) -> bool {
    let mut bytes = serial.bytes();
    let Some(first) = bytes.next() else {
        return true;
    };
    bytes.all(|b| b == first)
}

/// A counting sequence, ascending or descending by one across the whole string.
///
/// Compared in HEX-DIGIT VALUE space when the string is all hex digits, because
/// the measured DJI placeholder `123456789ABCDEF` counts 1..15 but is NOT an
/// ASCII run — `'9'` (0x39) to `'A'` (0x41) skips seven code points, so a raw
/// byte comparison misses exactly the string this rule exists to catch.
fn is_monotonic_run(serial: &str) -> bool {
    let values: Vec<u8> = match serial.bytes().map(hex_value).collect::<Option<Vec<u8>>>() {
        Some(hex) => hex,
        None => serial.bytes().collect(),
    };
    let ascending = values.windows(2).all(|w| w[1] == w[0].wrapping_add(1));
    let descending = values.windows(2).all(|w| w[0] == w[1].wrapping_add(1));
    ascending || descending
}

fn hex_value(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|d| d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::device::{DeviceKind, PlatformHints};
    use crate::sources::usb_attachment::UsbAttachment;
    use std::fs;
    use std::os::unix::fs as unix_fs;

    /// The serial the Osmo Pocket 3 reports on the board: a vendor placeholder,
    /// identical on every unit of the model.
    const PLACEHOLDER_SERIAL: &str = "123456789ABCDEF";

    /// A synthetic `/sys` modelling every path the resolver reads: the class
    /// entry and its `device` symlink, the USB interface directory that link
    /// resolves to, the USB device directory above it carrying
    /// `idVendor`/`idProduct`/`serial`/`busnum`/`devnum`, and the flat
    /// `/sys/bus/usb/devices` index the uniqueness scan walks.
    struct SysfsTree {
        root: PathBuf,
    }

    struct UsbDevice<'a> {
        port: &'a str,
        vid: &'a str,
        pid: &'a str,
        serial: Option<&'a str>,
        busnum: &'a str,
        devnum: &'a str,
    }

    impl SysfsTree {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("cerastream-uvcsel-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("create tree root");
            Self { root }
        }

        /// A USB device directory plus its `:1.0` interface child, indexed in
        /// `/sys/bus/usb/devices` exactly as the kernel indexes it. Returns the
        /// interface dir, which is where a class link points.
        fn usb_device(&self, spec: &UsbDevice<'_>) -> PathBuf {
            let device_dir = self
                .root
                .join("sys/devices/platform/usb-host/usb9")
                .join(spec.port);
            let interface_dir = device_dir.join(format!("{}:1.0", spec.port));
            fs::create_dir_all(&interface_dir).expect("create usb interface");
            for (attr, value) in [
                ("idVendor", spec.vid),
                ("idProduct", spec.pid),
                ("busnum", spec.busnum),
                ("devnum", spec.devnum),
            ] {
                fs::write(device_dir.join(attr), format!("{value}\n")).expect("usb attr");
            }
            if let Some(serial) = spec.serial {
                fs::write(device_dir.join("serial"), format!("{serial}\n")).expect("serial");
            }
            self.index(spec.port, &device_dir);
            interface_dir
        }

        /// `/sys/bus/usb/devices/<port>` → the real device dir, plus the
        /// interface entry the kernel also lists there (which has no `serial`).
        fn index(&self, port: &str, device_dir: &Path) {
            let index = self.root.join("sys/bus/usb/devices");
            fs::create_dir_all(&index).expect("create usb index");
            let _ = unix_fs::symlink(device_dir, index.join(port));
            let _ = unix_fs::symlink(
                device_dir.join(format!("{port}:1.0")),
                index.join(format!("{port}:1.0")),
            );
        }

        fn video_node(&self, node: &str, target: &Path) {
            let dir = self.root.join("sys/class/video4linux").join(node);
            fs::create_dir_all(&dir).expect("create class entry");
            unix_fs::symlink(target, dir.join("device")).expect("device symlink");
        }

        fn selector_for(&self, device: &DiscoveredDevice) -> Option<String> {
            resolve_under_root(&self.root, device)
        }
    }

    /// A UVC camera as the board's GStreamer probe surfaces it: the udev-style
    /// `ID_SERIAL` (which libuvc cannot match) and the vendor/product pair.
    fn camera(node: &str, vid: &str, pid: &str) -> DiscoveredDevice {
        DiscoveredDevice::new(
            DeviceKind::Video,
            "DJIPocket3: OsmoPocket3",
            Some(node.to_string()),
            Some(format!("DJI_DJIPocket3_{PLACEHOLDER_SERIAL}")),
        )
        .with_hints(PlatformHints {
            api: Some("v4l2".to_string()),
            driver: Some("uvcvideo".to_string()),
            bus: Some("usb-fc880000.usb-1".to_string()),
            vendor_id: Some(vid.to_string()),
            product_id: Some(pid.to_string()),
            object_path: None,
        })
    }

    fn osmo<'a>(
        port: &'a str,
        serial: Option<&'a str>,
        busnum: &'a str,
        devnum: &'a str,
    ) -> UsbDevice<'a> {
        UsbDevice {
            port,
            vid: "2ca3",
            pid: "0023",
            serial,
            busnum,
            devnum,
        }
    }

    // === the load-bearing property =========================================

    #[test]
    fn persist_regression_padded_serial_uses_address_without_changing_peers() {
        let tree = SysfsTree::new("padded");
        let dev = tree.usb_device(&osmo("9-1", Some("AC92Z "), "9", "4"));
        tree.video_node("video1", &dev);
        let first = camera("/dev/video1", "2ca3", "0023");
        assert_eq!(tree.selector_for(&first).as_deref(), Some("bus:9:4"));
        let peer = tree.usb_device(&osmo("9-2", Some("AC92Z"), "9", "7"));
        tree.video_node("video2", &peer);
        let second = camera("/dev/video2", "2ca3", "0023");
        assert_eq!(tree.selector_for(&second).as_deref(), Some("bus:9:7"));
        fs::write(dev.parent().unwrap().join("serial"), " ZZ19X\n").unwrap();
        assert_eq!(tree.selector_for(&first).as_deref(), Some("bus:9:4"));
        assert_eq!(tree.selector_for(&second).as_deref(), Some("serial:AC92Z"));
    }

    /// TWO cameras of the SAME model on DISTINCT ports — the case `vid:pid`
    /// cannot express. Each must resolve to the unit the operator picked.
    #[test]
    fn two_identical_cameras_resolve_to_the_operators_own_unit() {
        let tree = SysfsTree::new("dual-identical");
        let first = tree.usb_device(&osmo("9-1", Some(PLACEHOLDER_SERIAL), "9", "4"));
        let second = tree.usb_device(&osmo("9-2", Some(PLACEHOLDER_SERIAL), "9", "7"));
        tree.video_node("video1", &first);
        tree.video_node("video2", &second);

        let a = tree.selector_for(&camera("/dev/video1", "2ca3", "0023"));
        let b = tree.selector_for(&camera("/dev/video2", "2ca3", "0023"));

        assert_eq!(a.as_deref(), Some("bus:9:4"));
        assert_eq!(b.as_deref(), Some("bus:9:7"));
        assert_ne!(a, b, "an ambiguous selector opens the wrong camera");
    }

    /// Every open of a Start names the picked one of two identical cameras. Its first
    /// open takes the camera's node away, and the close gives it the lowest free number
    /// back, so a record made before that open can name no node, or the other camera's.
    #[test]
    fn an_identical_camera_keeps_its_unit_when_its_node_is_renumbered() {
        // The nodes after the first open and close, as [first camera, second camera].
        for (case, after) in [
            ("same numbers", ["video2", "video3"]),
            ("the first took a lower free number", ["video1", "video3"]),
            ("the second took a lower free number", ["video2", "video1"]),
            ("both closed and swapped numbers", ["video3", "video2"]),
        ] {
            let tree = SysfsTree::new("renumbered");
            let units = [("9-1", "4"), ("9-2", "7")].map(|(port, devnum)| {
                tree.usb_device(&osmo(port, Some(PLACEHOLDER_SERIAL), "9", devnum))
            });
            let records = [("/dev/video2", "usb:9-1"), ("/dev/video3", "usb:9-2")]
                .map(|(node, port)| camera(node, "2ca3", "0023").with_physical_group_id(port));
            let expected = [Some("bus:9:4".to_string()), Some("bus:9:7".to_string())];
            let resolve = || [&records[0], &records[1]].map(|record| tree.selector_for(record));

            tree.video_node("video2", &units[0]);
            tree.video_node("video3", &units[1]);
            assert_eq!(resolve(), expected, "{case}, first open");
            fs::remove_dir_all(tree.root.join("sys/class/video4linux")).expect("both open");
            assert_eq!(resolve(), expected, "{case}, no node listed yet");
            tree.video_node(after[0], &units[0]);
            tree.video_node(after[1], &units[1]);
            assert_eq!(resolve(), expected, "{case}, next open");
        }
    }

    /// The measured DJI placeholder is rejected as a serial, so the resolver
    /// falls through to the address — which still names exactly one unit.
    #[test]
    fn a_placeholder_serial_falls_back_to_the_bus_address() {
        let tree = SysfsTree::new("placeholder");
        let dev = tree.usb_device(&osmo("9-1", Some(PLACEHOLDER_SERIAL), "9", "4"));
        tree.video_node("video1", &dev);

        let selector = tree
            .selector_for(&camera("/dev/video1", "2ca3", "0023"))
            .expect("a selector");
        assert_eq!(selector, "bus:9:4");
        assert!(
            !selector.contains(PLACEHOLDER_SERIAL),
            "a placeholder serial must never be handed to the element: {selector}"
        );
    }

    /// A real, unique serial wins: it is the only tier that survives a replug
    /// into a different port.
    #[test]
    fn a_plausible_unique_serial_is_preferred_over_the_address() {
        let tree = SysfsTree::new("real-serial");
        let dev = tree.usb_device(&osmo("9-1", Some("A1B2C3D4E5"), "9", "4"));
        tree.video_node("video1", &dev);

        assert_eq!(
            tree.selector_for(&camera("/dev/video1", "2ca3", "0023"))
                .as_deref(),
            Some("serial:A1B2C3D4E5")
        );
    }

    /// Two units presenting the SAME plausible serial disqualify it for BOTH —
    /// the board's own `usb1`/`usb2` root hubs do exactly this with
    /// `xhci-hcd.12.auto`. Each still resolves to its own address.
    #[test]
    fn a_duplicated_plausible_serial_is_disqualified_for_both_devices() {
        let tree = SysfsTree::new("dup-serial");
        let first = tree.usb_device(&osmo("9-1", Some("xhci-hcd.12.auto"), "9", "4"));
        let second = tree.usb_device(&osmo("9-2", Some("xhci-hcd.12.auto"), "9", "7"));
        tree.video_node("video1", &first);
        tree.video_node("video2", &second);

        assert!(
            is_plausible_serial("xhci-hcd.12.auto"),
            "precondition: the string itself looks like a real serial"
        );
        assert_eq!(
            tree.selector_for(&camera("/dev/video1", "2ca3", "0023"))
                .as_deref(),
            Some("bus:9:4")
        );
        assert_eq!(
            tree.selector_for(&camera("/dev/video2", "2ca3", "0023"))
                .as_deref(),
            Some("bus:9:7")
        );
    }

    // === one verified unit across every open of a record =====================

    /// `record` as discovery lists it: with the attachment it verified at its port.
    fn discovered(tree: &SysfsTree, mut record: DiscoveredDevice) -> DiscoveredDevice {
        record.usb_attachment = UsbAttachment::for_node(&tree.root, &record);
        assert!(
            record.usb_attachment.is_some(),
            "discovery verified the unit"
        );
        record
    }

    /// The port `libuvch264src` opens for `selector` when libusb enumerates `order`:
    /// `serial:` and `vid:pid` take the first match, `bus:` only that address
    /// (gstlibuvcsrc `tests/test_device_select.c`).
    fn element_opens<'a>(tree: &SysfsTree, selector: &str, order: &[&'a str]) -> Option<&'a str> {
        let attr =
            |port: &str, name| read_attr(&tree.root.join("sys/bus/usb/devices").join(port), name);
        let is = |port: &str, name, value: &str| attr(port, name).as_deref() == Some(value);
        order
            .iter()
            .copied()
            .find(|port| match selector.split_once(':') {
                Some(("serial", serial)) => is(port, "serial", serial),
                Some(("bus", address)) => address.split_once(':').is_some_and(|(bus, number)| {
                    is(port, "busnum", bus) && is(port, "devnum", number)
                }),
                Some((vid, pid)) => is(port, "idVendor", vid) && is(port, "idProduct", pid),
                None => false,
            })
    }

    /// A Start opens its camera twice with one selector: the probe, then the live
    /// leg seconds later. A unit with the same plausible serial plugged in between,
    /// and listed first by libusb, must take neither open of the probed camera.
    #[test]
    fn a_twin_plugged_in_after_the_probe_never_takes_the_live_open() {
        let tree = SysfsTree::new("twin-after-probe");
        let probed = tree.usb_device(&osmo("9-1", Some("A1B2C3D4E5"), "9", "4"));
        tree.video_node("video1", &probed);
        let record = discovered(&tree, camera("/dev/video1", "2ca3", "0023"));
        let selector = tree.selector_for(&record).expect("a selector");
        assert_eq!(
            element_opens(&tree, &selector, &["9-1"]),
            Some("9-1"),
            "the probe"
        );

        tree.usb_device(&osmo("9-2", Some("A1B2C3D4E5"), "9", "7"));
        let twin_first = ["9-2", "9-1"];
        assert_eq!(
            element_opens(&tree, &selector, &twin_first),
            Some("9-1"),
            "{selector}: the live open after the twin arrived"
        );
        let again = tree.selector_for(&record).expect("a selector");
        assert_eq!(
            element_opens(&tree, &again, &twin_first),
            Some("9-1"),
            "{again}"
        );
    }

    /// A verified unit is named by its own address whatever its serial, and keeps it
    /// when the two nodes come back swapped after libuvc released them.
    #[test]
    fn a_verified_unit_is_named_by_its_own_address() {
        for (case, serials) in [
            ("unique", [Some("A1B2C3D4E5"), Some("Z9Y8X7W6V5")]),
            ("placeholder", [Some(PLACEHOLDER_SERIAL); 2]),
            ("shared", [Some("xhci-hcd.12.auto"); 2]),
            ("none", [None; 2]),
        ] {
            let tree = SysfsTree::new("verified");
            let units = [("9-1", "4", serials[0]), ("9-2", "7", serials[1])]
                .map(|(port, devnum, serial)| tree.usb_device(&osmo(port, serial, "9", devnum)));
            tree.video_node("video2", &units[0]);
            tree.video_node("video3", &units[1]);
            let records =
                [("/dev/video2", "usb:9-1"), ("/dev/video3", "usb:9-2")].map(|(node, port)| {
                    discovered(
                        &tree,
                        camera(node, "2ca3", "0023").with_physical_group_id(port),
                    )
                });
            let resolve = || records.each_ref().map(|record| tree.selector_for(record));
            let expected = ["bus:9:4", "bus:9:7"].map(|s| Some(s.to_string()));
            assert_eq!(resolve(), expected, "{case}");

            fs::remove_dir_all(tree.root.join("sys/class/video4linux")).expect("both open");
            tree.video_node("video2", &units[1]);
            tree.video_node("video3", &units[0]);
            assert_eq!(resolve(), expected, "{case}, nodes swapped");
        }
    }

    /// The attachment discovery verified stands until the unit at its port changes:
    /// a new address, a new device object at the same address, or none at all.
    #[test]
    fn a_verified_attachment_stops_standing_when_its_unit_changes() {
        let tree = SysfsTree::new("stands");
        let unit = tree.usb_device(&osmo("9-1", Some("A1B2C3D4E5"), "9", "4"));
        tree.video_node("video1", &unit);
        let record = discovered(&tree, camera("/dev/video1", "2ca3", "0023"));
        let attachment = record.usb_attachment.as_ref().expect("verified");
        let device = unit.parent().expect("the device directory").to_path_buf();
        assert!(attachment.stands(&tree.root), "as discovered");

        fs::write(device.join("devnum"), "8\n").unwrap();
        assert!(
            !attachment.stands(&tree.root),
            "re-enumerated at a new address"
        );
        fs::write(device.join("devnum"), "4\n").unwrap();
        assert!(attachment.stands(&tree.root), "the same unit again");
        assert!(!attachment.gone(&tree.root), "still there");

        fs::remove_file(device.join("devnum")).unwrap();
        fs::create_dir(device.join("devnum")).unwrap();
        assert!(!attachment.stands(&tree.root), "cannot be verified");
        assert!(!attachment.gone(&tree.root), "a failed read is no unplug");

        // Kept on disk under another name, so the new object cannot reuse its inode.
        fs::rename(&device, device.with_file_name("9-1.replaced")).unwrap();
        tree.usb_device(&osmo("9-1", Some("A1B2C3D4E5"), "9", "4"));
        assert!(
            !attachment.stands(&tree.root),
            "a new unit at the recycled address"
        );
        assert!(attachment.gone(&tree.root), "another unit is there");

        fs::remove_dir_all(&device).unwrap();
        assert!(!attachment.stands(&tree.root), "unplugged");
        assert!(attachment.gone(&tree.root), "nothing is there");
    }

    /// A camera that re-enumerates is still plugged in. An unplugged one is not, nor one
    /// with another model or another serial at its port, nor one discovery found no port for.
    #[test]
    fn a_re_enumerated_camera_is_still_plugged_in() {
        let tree = SysfsTree::new("plugged-in");
        let unit = tree.usb_device(&osmo("9-1", Some("A1B2C3D4E5"), "9", "4"));
        tree.video_node("video1", &unit);
        let mut record = discovered(&tree, camera("/dev/video1", "2ca3", "0023"));
        record.portable_serial = Some("A1B2C3D4E5".into());
        let device = unit.parent().expect("the device directory").to_path_buf();
        assert!(still_plugged_in(&tree.root, &record), "as discovered");
        fs::create_dir_all(tree.root.join("run/udev/data")).unwrap();
        fs::write(device.join("dev"), "189:1027\n").unwrap();
        for (serial, own) in [("K1L2M3N4O5", false), ("A1B2C3D4E5", true)] {
            let known = format!("E:ID_SERIAL_SHORT={serial}\n");
            fs::write(tree.root.join("run/udev/data/c189:1027"), known).unwrap();
            assert_eq!(still_plugged_in(&tree.root, &record), own, "{serial}");
        }
        let unverified = camera("/dev/video1", "2ca3", "0023");
        assert!(!still_plugged_in(&tree.root, &unverified), "no port");

        fs::write(device.join("devnum"), "8\n").unwrap();
        assert!(!attachment_stands(&tree.root, &record));
        assert!(still_plugged_in(&tree.root, &record), "re-enumerated");
        fs::write(device.join("idProduct"), "0080\n").unwrap();
        assert!(!still_plugged_in(&tree.root, &record), "another model");

        fs::remove_dir_all(&device).unwrap();
        assert!(!still_plugged_in(&tree.root, &record), "unplugged");
    }

    /// A verified attachment whose unit reports another model than the record names,
    /// the vendor's other product included, does not stand, whatever its route: the
    /// record is not that camera. A record naming no model is judged by its attachment
    /// alone.
    #[test]
    fn an_attachment_on_another_model_does_not_stand() {
        let tree = SysfsTree::new("another-model");
        let other = tree.usb_device(&UsbDevice {
            port: "9-1",
            vid: "19f7",
            pid: "0080",
            serial: Some("A1B2C3D4E5"),
            busnum: "9",
            devnum: "4",
        });
        tree.video_node("video1", &other);
        let record = |vid, pid| discovered(&tree, camera("/dev/video1", vid, pid));
        let mut unnamed = record("19f7", "0080");
        unnamed.platform_hints.vendor_id = None;
        unnamed.platform_hints.product_id = None;
        let records = [
            record("2ca3", "0023"),
            record("19f7", "0023"),
            record("19f7", "0080"),
            unnamed,
        ];
        assert!(records.iter().all(|record| record.usb_attachment.is_some()));
        assert_eq!(
            records
                .each_ref()
                .map(|record| attachment_stands(&tree.root, record)),
            [false, false, true, true]
        );
    }

    // === the verification gate ==============================================

    /// The walk landing on a unit whose ids disagree with the record means the
    /// node was renumbered onto DIFFERENT hardware. Emitting that unit's address
    /// would open the wrong camera with full confidence, so the resolver refuses
    /// it and degrades to the last-resort tier.
    #[test]
    fn a_walk_onto_mismatched_hardware_degrades_to_vendor_product() {
        let tree = SysfsTree::new("mismatch");
        let other = tree.usb_device(&UsbDevice {
            port: "9-1",
            vid: "19f7",
            pid: "0080",
            serial: Some("A1B2C3D4E5"),
            busnum: "9",
            devnum: "4",
        });
        tree.video_node("video1", &other);

        assert_eq!(
            tree.selector_for(&camera("/dev/video1", "2ca3", "0023"))
                .as_deref(),
            Some("2ca3:0023"),
        );
    }

    /// No USB directory to walk (a SoC HDMI-RX node, or a host with no such
    /// node at all): the previous behavior stands, unchanged.
    #[test]
    fn an_unwalkable_device_keeps_the_vendor_product_selector() {
        let tree = SysfsTree::new("unwalkable");
        assert_eq!(
            tree.selector_for(&camera("/dev/video7", "2ca3", "0023"))
                .as_deref(),
            Some("2ca3:0023")
        );
        let no_ids = DiscoveredDevice::video("HDMI RX", "/dev/video0");
        assert_eq!(tree.selector_for(&no_ids), None);
    }

    /// A serial file that is present but EMPTY (the board's Terminus hub) is not
    /// a serial. The address answers instead.
    #[test]
    fn an_empty_serial_file_is_not_a_serial() {
        let tree = SysfsTree::new("empty-serial");
        let dev = tree.usb_device(&osmo("9-1", Some(""), "9", "4"));
        tree.video_node("video1", &dev);

        assert_eq!(
            tree.selector_for(&camera("/dev/video1", "2ca3", "0023"))
                .as_deref(),
            Some("bus:9:4")
        );
    }

    /// An address the element's parser would reject (`bus:`/`addr` are decimal
    /// 0..255) must never be emitted — a malformed selector fails `start()`
    /// outright, which is strictly worse than the vendor:product fallback.
    #[test]
    fn an_out_of_range_address_degrades_instead_of_emitting_a_reject() {
        let tree = SysfsTree::new("bad-address");
        let dev = tree.usb_device(&osmo("9-1", None, "9", "600"));
        tree.video_node("video1", &dev);

        assert_eq!(
            tree.selector_for(&camera("/dev/video1", "2ca3", "0023"))
                .as_deref(),
            Some("2ca3:0023")
        );
    }

    // === re-resolution ======================================================

    /// The whole point of resolving at open time: the SAME camera, replugged
    /// into another port, gets the address it has NOW. A cached one would name
    /// whatever unit inherited the old address.
    #[test]
    fn a_replug_resolves_the_new_address_not_the_old_one() {
        let tree = SysfsTree::new("replug");
        let before = tree.usb_device(&osmo("9-1", Some(PLACEHOLDER_SERIAL), "9", "4"));
        tree.video_node("video1", &before);
        let device = camera("/dev/video1", "2ca3", "0023");
        assert_eq!(tree.selector_for(&device).as_deref(), Some("bus:9:4"));

        let replugged = SysfsTree::new("replug-after");
        let after = replugged.usb_device(&osmo("9-2", Some(PLACEHOLDER_SERIAL), "9", "9"));
        replugged.video_node("video1", &after);
        assert_eq!(replugged.selector_for(&device).as_deref(), Some("bus:9:9"));
    }

    // === the plausibility rule ==============================================

    #[test]
    fn placeholder_shapes_are_rejected_without_a_vendor_table() {
        for junk in [
            PLACEHOLDER_SERIAL,
            "0123456789",
            "00000000",
            "AAAAAAAA",
            "abc",
            "serial",
            "N/A",
            "unknown",
            "with space",
            "",
        ] {
            assert!(!is_plausible_serial(junk), "{junk} must be rejected");
        }
        for real in ["A1B2C3D4E5", "xhci-hcd.12.auto", "00e04c000001", "SN-A1"] {
            assert!(is_plausible_serial(real), "{real} must be accepted");
        }
    }
}
