//! Which single PHYSICAL device two kernel personalities belong to (ADR-0008).
//!
//! A UVC camera is one USB device that the kernel surfaces twice: a `uvcvideo`
//! video node (`/dev/videoN`) and a `snd_usb_audio` ALSA card (`hw:N,0`). They
//! are separate `GstDevice`s from separate providers, and nothing on the wire
//! relates them — [`naming::stable_identity`](super::naming::stable_identity)
//! cannot, because the two personalities land in different precedence branches
//! and the ALSA row carries no vendor/product id at all.
//!
//! This module answers the missing question — *which audio interface belongs to
//! the camera I just picked?* — with a plain sysfs walk. Both personalities hang
//! off ONE USB **device** directory, so ascending from each class link to the
//! nearest ancestor holding `idVendor` + `idProduct` lands them on the same
//! directory. Its basename is the group key: `usb:5-1`.
//!
//! # Three properties worth stating outright
//!
//!   * **Topology only — the serial is NEVER in the key.** The DJI Osmo Pocket 3
//!     on the shipping board reports `serial` = `123456789ABCDEF`, a vendor
//!     placeholder identical on every unit, so a serial-bearing key COLLIDES
//!     across two identical cameras — exactly the case a group key exists to
//!     separate. [`PhysicalIdentity::hardware_serial`] carries it as a
//!     diagnostic; nothing may key behavior on it.
//!   * **`None` never matches.** A non-USB source (SoC HDMI-RX, onboard codec,
//!     Bluetooth, test pattern) has no group. Two `None`s are NOT a group — go
//!     through [`same_physical_group`], never `==` on the raw `Option`s.
//!   * **No vendor conditional anywhere.** The walk is uniform across all
//!     hardware; there is no per-model table (ADR-0008 §9 rejects that pattern).
//!
//! # Contract
//!
//! The walk is keyed only from data the discovery path already holds reliably —
//! the video node path and the ALSA card number/id — because provider properties
//! are namespace-fragmented and the device image ships no PipeWire (`props.rs`).
//! [`group_id_under_root`] takes the filesystem root as a parameter, so the
//! identical walk runs against a synthetic sysfs tree in unit tests with no
//! capture hardware present; that seam IS the portability proof.
//!
//! Derivation runs ONCE, at discovery (`monitor::to_discovered`), and the result
//! is cached on the [`DiscoveredDevice`]. It must never be recomputed in the
//! `list-devices` projection: while libuvc holds a camera its `uvcvideo` driver
//! is detached and `/sys/class/video4linux/videoN` no longer exists, so a
//! projection-time walk would return `None` for exactly the device the operator
//! is streaming from.

use std::path::{Path, PathBuf};

use super::device::{DeviceKind, DiscoveredDevice};

/// The live sysfs mount. Tests substitute a synthetic tree through
/// [`group_id_under_root`] instead.
const REAL_ROOT: &str = "/";

/// The two physical facts one sysfs walk yields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhysicalIdentity {
    /// `usb:<topology-token>` when the device sits behind a USB device
    /// directory; `None` for every source that does not (see the module doc).
    pub group_id: Option<String>,
    /// The raw sysfs USB serial. DIAGNOSTIC ONLY. Never part of
    /// [`group_id`](Self::group_id), never read for matching or selection.
    pub hardware_serial: Option<String>,
}

/// The physical group key of `device`, derived from the live `/sys`.
#[must_use]
pub fn physical_group_id(device: &DiscoveredDevice) -> Option<String> {
    group_id_under_root(Path::new(REAL_ROOT), device)
}

/// Both physical facts in ONE walk, from the live `/sys`.
#[must_use]
pub fn physical_identity(device: &DiscoveredDevice) -> PhysicalIdentity {
    identity_under_root(Path::new(REAL_ROOT), device)
}

/// Resolve `device`'s physical identity and cache it on the record.
///
/// This is the SOLE derivation site, and it belongs to the DISCOVERY path
/// (`monitor::to_discovered`, which the ALSA rescan also normalizes through).
/// Deriving instead at `list-devices` projection time is the mistake this
/// function exists to prevent: while libuvc holds a camera its `uvcvideo`
/// driver is detached and `/sys/class/video4linux/videoN` no longer exists, so
/// the walk would answer `None` for exactly the device being streamed. The
/// held-device snapshot carries this cached value through instead.
#[must_use]
pub fn attach_physical_identity(mut device: DiscoveredDevice) -> DiscoveredDevice {
    let root = Path::new(REAL_ROOT);
    if let Some(dir) = usb_device_dir_under_root(root, &device) {
        device.physical_group_id = usb_group_key(&dir);
        device.portable_serial = cached_usb_serial(root, &dir).ok().flatten();
        if device.kind != DeviceKind::Video {
            device.hardware_serial = raw_usb_serial(&dir);
        }
        device.usb_attachment = super::usb_attachment::UsbAttachment::read(&dir);
    }
    device
}

/// Called by the video probe worker, never by inventory or the supervisor.
pub fn read_video_hardware_serial(device: &mut DiscoveredDevice) {
    let root = Path::new(REAL_ROOT);
    device.hardware_serial = usb_device_dir_under_root(root, device).and_then(|dir| {
        let expected = device.usb_attachment.as_ref()?;
        if super::usb_attachment::UsbAttachment::read(&dir).as_ref() != Some(expected) {
            return None;
        }
        let value = raw_usb_serial(&dir);
        (super::usb_attachment::UsbAttachment::for_node(root, device).as_ref() == Some(expected))
            .then_some(value)
            .flatten()
    });
}

fn raw_usb_serial(dir: &Path) -> Option<String> {
    let serial = std::fs::read_to_string(dir.join("serial")).ok()?;
    let trimmed = serial.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Whether two group keys name the SAME physical device.
///
/// `None` never matches — not another `None`, not itself, not a USB group.
/// Treating absent-and-absent as a match would merge every HDMI and onboard
/// source into one bogus group, so every comparison goes through here.
#[must_use]
pub fn same_physical_group(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b)
}

/// Carry the physical facts a RE-observation of the same device lost.
///
/// Derivation is supposed to run once, at discovery — but a re-enumeration
/// re-runs it, and the walk answers `None` whenever the class entry is missing
/// at that instant. That is not an edge case: it is the whole time libuvc holds
/// a camera (`uvcvideo` detached, `/sys/class/video4linux/videoN` gone), and a
/// window in the middle of an otherwise healthy session for a device that
/// re-registers its node without ever leaving the bus.
///
/// So a fresh observation may UPDATE a group id — the unit moved ports and the
/// new topology is the truth — but it may never ERASE one. Only a real removal,
/// which drops the record outright, clears it. Without this rule the camera
/// falls out of its own group mid-session, Auto audio (whose ONLY link from a
/// camera to its ALSA card is that group) unbinds, and it flaps back one
/// enumeration later.
pub fn carry_physical_identity(fresh: &mut DiscoveredDevice, previous: &DiscoveredDevice) {
    if fresh.physical_group_id.is_none() {
        fresh
            .physical_group_id
            .clone_from(&previous.physical_group_id);
    }
    if fresh.hardware_serial.is_none() {
        fresh.hardware_serial.clone_from(&previous.hardware_serial);
    }
}

/// [`physical_group_id`] with an injectable filesystem root — the portability
/// seam a synthetic sysfs tree drives in unit tests.
#[must_use]
pub(super) fn group_id_under_root(root: &Path, device: &DiscoveredDevice) -> Option<String> {
    usb_group_key(&usb_device_dir_under_root(root, device)?)
}

/// The USB **device** directory `device`'s class entry hangs off, or `None` when
/// it does not sit behind one.
///
/// This is the shared first half of every USB-fact derivation: the group key
/// below reads its basename, and [`super::uvc_selector`] reads the `serial` /
/// `busnum` / `devnum` attributes out of the same directory at open time. Both
/// therefore stand on ONE walk with one set of rules, which is why the selector
/// can never disagree with the group about which physical unit it means.
#[must_use]
pub(super) fn usb_device_dir_under_root(root: &Path, device: &DiscoveredDevice) -> Option<PathBuf> {
    class_link_for(root, device)
        .and_then(|link| std::fs::canonicalize(link).ok())
        .and_then(|start| ascend_to_usb_device(&start))
}

/// The whole walk: class link → canonicalize → ascend to the USB device
/// directory → key plus diagnostic serial.
#[must_use]
pub(super) fn identity_under_root(root: &Path, device: &DiscoveredDevice) -> PhysicalIdentity {
    let Some(usb_dir) = usb_device_dir_under_root(root, device) else {
        return PhysicalIdentity::default();
    };
    PhysicalIdentity {
        group_id: usb_group_key(&usb_dir),
        hardware_serial: raw_usb_serial(&usb_dir),
    }
}

/// Where the walk STARTS: the kernel's `device` symlink under the device's own
/// class directory. The only per-kind difference in the whole derivation.
fn class_link_for(root: &Path, device: &DiscoveredDevice) -> Option<PathBuf> {
    let class_entry = match device.kind {
        DeviceKind::Video => root
            .join("sys/class/video4linux")
            .join(video_node_name(device.path.as_deref()?)?),
        DeviceKind::Audio => root
            .join("sys/class/sound")
            .join(format!("card{}", alsa_card_number(root, device)?)),
    };
    Some(class_entry.join("device"))
}

/// Ascend to the nearest ancestor holding BOTH `idVendor` and `idProduct` —
/// the USB **device** directory.
///
/// A USB *interface* directory (`5-1:1.0`, where the class link lands) carries
/// neither, so the ascent can never stop on one. That is what strips the
/// `:config.interface` suffix — by construction, not by string surgery.
/// Reaching the filesystem root without finding one means the device is not on
/// USB at all.
fn ascend_to_usb_device(start: &Path) -> Option<PathBuf> {
    let mut dir = start;
    loop {
        if dir.join("idVendor").is_file() && dir.join("idProduct").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// `/sys/devices/platform/…/usb5/5-1` → `usb:5-1`.
///
/// The topology token is lowercased and NOTHING else is normalized: no trimming
/// of digits, no re-ordering, no vendor-specific rewriting.
pub(super) fn usb_group_key(usb_dir: &Path) -> Option<String> {
    let token = usb_dir.file_name()?.to_str()?.trim().to_ascii_lowercase();
    (!token.is_empty()).then(|| format!("usb:{token}"))
}

/// Discovery can observe a stuck device even after the engine rejects it.
/// Read the cached diagnostic rather than taking the USB device's kernel lock.
pub(super) fn cached_usb_serial(root: &Path, usb_dir: &Path) -> std::io::Result<Option<String>> {
    let dev = std::fs::read_to_string(usb_dir.join("dev"))?;
    let parse_error =
        || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid USB dev number");
    let (major, minor) = dev.trim().split_once(':').ok_or_else(parse_error)?;
    let major = major.parse::<u32>().map_err(|_| parse_error())?;
    let minor = minor.parse::<u32>().map_err(|_| parse_error())?;
    let data = std::fs::read_to_string(root.join(format!("run/udev/data/c{major}:{minor}")))?;
    Ok(data
        .lines()
        .find_map(|line| line.strip_prefix("E:ID_SERIAL_SHORT="))
        .filter(|serial| !serial.is_empty())
        .map(str::to_owned))
}

/// `/dev/video1` → `video1`. Anything that is not a `/dev/videoN` node yields
/// `None`: there is no class entry to start from.
fn video_node_name(path: &str) -> Option<&str> {
    let node = path.strip_prefix("/dev/")?;
    let index = node.strip_prefix("video")?;
    let numeric = !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit());
    numeric.then_some(node)
}

/// The ALSA card NUMBER, which is what names the `/sys/class/sound/cardN` entry.
///
/// The device path usually carries it outright (`hw:1,0`). When it names the
/// card by id instead (`hw:CARD=Pocket3,DEV=0`) — or carries no card at all —
/// the id is matched against the `card*/id` files, because only the number
/// addresses sysfs.
fn alsa_card_number(root: &Path, device: &DiscoveredDevice) -> Option<u32> {
    let field = device.path.as_deref().and_then(alsa_card_field);
    if let Some(number) = field.and_then(|field| field.parse::<u32>().ok()) {
        return Some(number);
    }
    let id = field
        .and_then(|field| field.strip_prefix("CARD="))
        .or(device.alsa_card_id.as_deref())?;
    card_number_by_id(root, id.trim())
}

/// The card field of an ALSA device path: `hw:1,0` → `1`,
/// `hw:CARD=Pocket3,DEV=0` → `CARD=Pocket3`.
fn alsa_card_field(path: &str) -> Option<&str> {
    let (_, rest) = path.split_once(':')?;
    let field = rest.split(',').next()?.trim();
    (!field.is_empty()).then_some(field)
}

/// Scan `/sys/class/sound/card*/id` for `id` and return that card's number.
fn card_number_by_id(root: &Path, id: &str) -> Option<u32> {
    if id.is_empty() {
        return None;
    }
    for entry in std::fs::read_dir(root.join("sys/class/sound"))
        .ok()?
        .flatten()
    {
        let name = entry.file_name();
        let Some(number) = name
            .to_str()
            .and_then(|name| name.strip_prefix("card"))
            .and_then(|number| number.parse::<u32>().ok())
        else {
            continue;
        };
        let card_id = std::fs::read_to_string(entry.path().join("id")).unwrap_or_default();
        if card_id.trim() == id {
            return Some(number);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs as unix_fs;

    /// The serial the Osmo Pocket 3 actually reports on the board (2026-07-28):
    /// a vendor PLACEHOLDER, identical on every unit of the model.
    const PLACEHOLDER_SERIAL: &str = "123456789ABCDEF";

    /// A synthetic `/sys` a test builds device by device, standing in for the
    /// board's. Every path the walker reads is modelled: the class entries under
    /// `sys/class/{video4linux,sound}`, their `device` symlinks, the USB
    /// interface directories those resolve to, and the USB device directories
    /// carrying `idVendor` / `idProduct` / `serial`.
    struct SysfsTree {
        root: PathBuf,
    }

    impl SysfsTree {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("cerastream-physgroup-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("create tree root");
            Self { root }
        }

        /// A USB device directory on the board's own controller path, plus an
        /// interface child — the directory a class link actually resolves to.
        fn usb_interface(&self, port: &str, interface: &str, serial: Option<&str>) -> PathBuf {
            self.usb_interface_under(
                "sys/devices/platform/usb-host/usb5",
                port,
                interface,
                serial,
            )
        }

        /// The same, under an arbitrary host-controller path: the walk knows
        /// nothing about the SoC or the PCI root above it.
        fn usb_interface_under(
            &self,
            controller: &str,
            port: &str,
            interface: &str,
            serial: Option<&str>,
        ) -> PathBuf {
            let device_dir = self.root.join(controller).join(port);
            let interface_dir = device_dir.join(interface);
            fs::create_dir_all(&interface_dir).expect("create usb interface");
            fs::write(device_dir.join("idVendor"), "2ca3\n").expect("idVendor");
            fs::write(device_dir.join("idProduct"), "0023\n").expect("idProduct");
            if let Some(serial) = serial {
                let minor = port.bytes().fold(0_u32, |key, byte| {
                    key.wrapping_mul(31).wrapping_add(u32::from(byte))
                });
                let data = self.root.join("run/udev/data");
                fs::create_dir_all(&data).expect("udev database");
                fs::write(device_dir.join("dev"), format!("189:{minor}\n")).expect("dev");
                fs::write(device_dir.join("serial"), format!("{serial}\n")).expect("live serial");
                fs::write(
                    data.join(format!("c189:{minor}")),
                    format!("E:ID_SERIAL_SHORT={serial}\n"),
                )
                .expect("cached serial");
            }
            interface_dir
        }

        /// A non-USB platform device directory (the SoC HDMI-RX port, the
        /// onboard I2S codec): no `idVendor`/`idProduct` anywhere above it.
        fn platform_device(&self, name: &str) -> PathBuf {
            let dir = self.root.join("sys/devices/platform").join(name);
            fs::create_dir_all(&dir).expect("create platform device");
            dir
        }

        /// `/sys/class/video4linux/<node>/device` → `target`.
        fn video_node(&self, node: &str, target: &Path) {
            self.class_link("sys/class/video4linux", node, target);
        }

        /// Delete a class entry: the kernel state while `uvcvideo` is detached
        /// under libuvc, and the window a re-registering device passes through.
        fn detach_video_node(&self, node: &str) {
            fs::remove_dir_all(self.root.join("sys/class/video4linux").join(node))
                .expect("detach video node");
        }

        /// `/sys/class/sound/card<number>/{id,device}`.
        fn sound_card(&self, number: u32, id: &str, target: &Path) {
            let entry = format!("card{number}");
            self.class_link("sys/class/sound", &entry, target);
            fs::write(
                self.root.join("sys/class/sound").join(&entry).join("id"),
                format!("{id}\n"),
            )
            .expect("card id");
        }

        fn class_link(&self, class: &str, entry: &str, target: &Path) {
            let dir = self.root.join(class).join(entry);
            fs::create_dir_all(&dir).expect("create class entry");
            unix_fs::symlink(target, dir.join("device")).expect("device symlink");
        }

        fn group_of(&self, device: &DiscoveredDevice) -> Option<String> {
            group_id_under_root(&self.root, device)
        }

        fn identity_of(&self, device: &DiscoveredDevice) -> PhysicalIdentity {
            identity_under_root(&self.root, device)
        }
    }

    /// An ALSA capture device as the board surfaces it: a card id, and NO
    /// vendor/product/serial (the image ships no PipeWire, so
    /// `alsadeviceprovider` publishes `alsa.*` and nothing else).
    fn alsa_device(card_id: &str, path: &str) -> DiscoveredDevice {
        DiscoveredDevice::audio("USB Audio", path).with_alsa_card_id(card_id)
    }

    // === the load-bearing property =========================================

    #[test]
    fn a_camera_and_its_audio_interface_resolve_to_the_same_group() {
        let tree = SysfsTree::new("pair");
        // ONE physical device, two personalities on two interfaces of it.
        let video_if = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        let audio_if = tree.usb_interface("5-1", "5-1:3.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &video_if);
        tree.sound_card(1, "Pocket3", &audio_if);

        let camera = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1");
        let audio = alsa_device("Pocket3", "hw:1,0");

        assert_eq!(tree.group_of(&camera).as_deref(), Some("usb:5-1"));
        assert_eq!(tree.group_of(&audio).as_deref(), Some("usb:5-1"));
        assert!(same_physical_group(
            tree.group_of(&camera).as_deref(),
            tree.group_of(&audio).as_deref(),
        ));
    }

    #[test]
    fn two_identical_cameras_on_distinct_ports_resolve_to_distinct_groups() {
        let tree = SysfsTree::new("two-ports");
        let first = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        let second = tree.usb_interface("5-2", "5-2:1.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &first);
        tree.video_node("video2", &second);

        let a = tree.group_of(&DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1"));
        let b = tree.group_of(&DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video2"));

        assert_eq!(a.as_deref(), Some("usb:5-1"));
        assert_eq!(b.as_deref(), Some("usb:5-2"));
        assert!(!same_physical_group(a.as_deref(), b.as_deref()));
    }

    #[test]
    fn an_identical_placeholder_serial_does_not_collapse_two_groups() {
        let tree = SysfsTree::new("placeholder-serial");
        // Both units ship the SAME serial — the measured board case that forces
        // a topology-only key. Each camera's own audio interface must still
        // group with ITS camera and with neither of the other unit's.
        let cam_a = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        let aud_a = tree.usb_interface("5-1", "5-1:3.0", Some(PLACEHOLDER_SERIAL));
        let cam_b = tree.usb_interface("5-2", "5-2:1.0", Some(PLACEHOLDER_SERIAL));
        let aud_b = tree.usb_interface("5-2", "5-2:3.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &cam_a);
        tree.video_node("video2", &cam_b);
        tree.sound_card(1, "Pocket3", &aud_a);
        tree.sound_card(2, "Pocket3_1", &aud_b);

        let a = tree.identity_of(&DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1"));
        let b = tree.identity_of(&DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video2"));
        let a_audio = tree.group_of(&alsa_device("Pocket3", "hw:1,0"));
        let b_audio = tree.group_of(&alsa_device("Pocket3_1", "hw:2,0"));

        assert_eq!(a.hardware_serial, b.hardware_serial, "same placeholder");
        assert_ne!(a.group_id, b.group_id, "topology separates them anyway");
        assert!(same_physical_group(
            a.group_id.as_deref(),
            a_audio.as_deref()
        ));
        assert!(same_physical_group(
            b.group_id.as_deref(),
            b_audio.as_deref()
        ));
        assert!(!same_physical_group(
            a.group_id.as_deref(),
            b_audio.as_deref()
        ));
    }

    // === key construction ===================================================

    #[test]
    fn the_group_key_is_the_usb_device_dir_never_the_interface_dir() {
        let tree = SysfsTree::new("interface-dir");
        let interface = tree.usb_interface("5-1", "5-1:1.0", None);
        tree.video_node("video1", &interface);

        let key = tree
            .group_of(&DiscoveredDevice::video("Cam", "/dev/video1"))
            .expect("a USB group");
        assert_eq!(key, "usb:5-1");
        // The `:config.interface` suffix is stripped by construction: the ascent
        // never stands on a directory that has one.
        assert!(!key.contains(":1.0"), "interface suffix leaked into {key}");
    }

    #[test]
    fn the_topology_token_is_lowercased_and_nothing_else_is_normalized() {
        let tree = SysfsTree::new("normalization");
        let interface = tree.usb_interface("5-1.B", "5-1.B:1.0", None);
        tree.video_node("video1", &interface);

        // Lowercased — and the separators the kernel put there survive intact.
        assert_eq!(
            tree.group_of(&DiscoveredDevice::video("Cam", "/dev/video1"))
                .as_deref(),
            Some("usb:5-1.b"),
        );
    }

    /// The walk reads only kernel interfaces — `/sys/class/*` and USB device
    /// directories — so an x86 host's PCI-rooted controller path produces the
    /// same shape of key as the board's platform-rooted one. This test IS the
    /// portability claim; there is no x86 hardware assertion behind it.
    #[test]
    fn an_x86_pci_rooted_controller_path_groups_exactly_as_the_board_does() {
        let tree = SysfsTree::new("x86");
        let controller = "sys/devices/pci0000:00/0000:00:14.0/usb1";
        let video_if = tree.usb_interface_under(controller, "1-2", "1-2:1.0", None);
        let audio_if = tree.usb_interface_under(controller, "1-2", "1-2:3.0", None);
        tree.video_node("video0", &video_if);
        tree.sound_card(1, "NTUSB", &audio_if);

        let camera = tree.group_of(&DiscoveredDevice::video("Cam Link 4K", "/dev/video0"));
        let audio = tree.group_of(&alsa_device("NTUSB", "hw:1,0"));

        assert_eq!(camera.as_deref(), Some("usb:1-2"));
        assert!(same_physical_group(camera.as_deref(), audio.as_deref()));
    }

    #[test]
    fn an_alsa_card_named_by_id_resolves_through_the_card_id_file() {
        let tree = SysfsTree::new("card-by-id");
        let interface = tree.usb_interface("5-1", "5-1:3.0", None);
        tree.sound_card(1, "Pocket3", &interface);

        // Three spellings that carry no card NUMBER, all resolved by matching
        // the card id against `/sys/class/sound/card*/id`.
        for path in ["hw:CARD=Pocket3,DEV=0", "plughw:CARD=Pocket3", "default"] {
            assert_eq!(
                tree.group_of(&alsa_device("Pocket3", path)).as_deref(),
                Some("usb:5-1"),
                "{path} must resolve through the card id file",
            );
        }
    }

    // === the None cases =====================================================

    #[test]
    fn a_non_usb_video_node_has_no_group() {
        let tree = SysfsTree::new("hdmirx");
        let hdmirx = tree.platform_device("fdee0000.hdmirx-controller");
        tree.video_node("video0", &hdmirx);

        assert_eq!(
            tree.group_of(&DiscoveredDevice::video("rk_hdmirx", "/dev/video0")),
            None
        );
    }

    #[test]
    fn an_onboard_audio_card_has_no_group() {
        let tree = SysfsTree::new("onboard-audio");
        let codec = tree.platform_device("fe470000.i2s");
        tree.sound_card(0, "rockchipes8388", &codec);

        assert_eq!(
            tree.group_of(&alsa_device("rockchipes8388", "hw:0,0")),
            None
        );
    }

    #[test]
    fn a_device_with_no_path_has_no_group() {
        let tree = SysfsTree::new("no-path");
        // The test-pattern source, and an audio device the provider gave neither
        // a path nor a card id: nothing to key a class link on.
        let test_pattern = DiscoveredDevice::new(DeviceKind::Video, "Test Pattern", None, None);
        let nameless = DiscoveredDevice::new(DeviceKind::Audio, "Audio", None, None);

        assert_eq!(tree.group_of(&test_pattern), None);
        assert_eq!(tree.group_of(&nameless), None);
        // A video path that is not a `/dev/videoN` node is equally unkeyable.
        assert_eq!(
            tree.group_of(&DiscoveredDevice::video("Cam", "/dev/media0")),
            None
        );
    }

    #[test]
    fn an_ascent_that_reaches_the_root_without_a_usb_device_dir_yields_none() {
        let tree = SysfsTree::new("no-usb-ancestor");
        // A deep device path whose every ancestor — inside the tree and above it
        // — lacks `idVendor`/`idProduct`. The ascent terminates at `/`.
        let deep = tree.platform_device("soc/bus/nested/leaf");
        tree.video_node("video3", &deep);

        assert_eq!(
            tree.group_of(&DiscoveredDevice::video("Odd", "/dev/video3")),
            None
        );
    }

    /// An embedded-hub / composite enclosure whose members sit behind DIFFERENT
    /// USB device directories is a documented SAFE FALSE-NEGATIVE: they get
    /// distinct groups and never auto-match. Enclosure identity is never guessed.
    #[test]
    fn a_composite_enclosure_behind_an_internal_hub_stays_two_groups() {
        let tree = SysfsTree::new("embedded-hub");
        let camera = tree.usb_interface("5-1.1", "5-1.1:1.0", None);
        let audio = tree.usb_interface("5-1.2", "5-1.2:3.0", None);
        tree.video_node("video1", &camera);
        tree.sound_card(1, "EnclosureAudio", &audio);

        let video_group = tree.group_of(&DiscoveredDevice::video("Enclosure Cam", "/dev/video1"));
        let audio_group = tree.group_of(&alsa_device("EnclosureAudio", "hw:1,0"));

        assert_eq!(video_group.as_deref(), Some("usb:5-1.1"));
        assert_eq!(audio_group.as_deref(), Some("usb:5-1.2"));
        assert!(
            !same_physical_group(video_group.as_deref(), audio_group.as_deref()),
            "a guessed enclosure identity would be worse than no match",
        );
    }

    // === the serial, and the Item C rule ====================================

    #[test]
    fn raw_hardware_serial_is_not_replaced_by_a_different_or_missing_udev_hint() {
        let tree = SysfsTree::new("serial-provenance");
        let interface = tree.usb_interface("5-1", "5-1:1.0", Some("cached-id"));
        tree.video_node("video1", &interface);
        let usb = interface.parent().unwrap();
        let row = DiscoveredDevice::video("USB", "/dev/video1");
        fs::write(usb.join("serial"), "raw-id\n").unwrap();
        assert_eq!(
            tree.identity_of(&row).hardware_serial.as_deref(),
            Some("raw-id")
        );
        fs::remove_file(usb.join("dev")).unwrap();
        assert_eq!(
            tree.identity_of(&row).hardware_serial.as_deref(),
            Some("raw-id")
        );
    }

    #[test]
    fn the_hardware_serial_is_read_but_never_enters_the_key() {
        let tree = SysfsTree::new("serial");
        let interface = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &interface);

        let identity =
            tree.identity_of(&DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1"));
        assert_eq!(
            identity.hardware_serial.as_deref(),
            Some(PLACEHOLDER_SERIAL)
        );
        let key = identity.group_id.expect("a USB group");
        assert_eq!(key, "usb:5-1");
        assert!(
            !key.contains(PLACEHOLDER_SERIAL),
            "serial leaked into {key}"
        );
    }

    #[test]
    fn a_none_group_never_matches_another_none_group() {
        assert!(!same_physical_group(None, None));
        assert!(!same_physical_group(Some("usb:5-1"), None));
        assert!(!same_physical_group(None, Some("usb:5-1")));
        assert!(!same_physical_group(Some("usb:5-1"), Some("usb:5-2")));
        assert!(same_physical_group(Some("usb:5-1"), Some("usb:5-1")));
    }

    /// The re-derivation hazard at its seam. Same device, same tree; the only
    /// variable is whether the class entry exists at the instant the walk runs. A
    /// re-enumeration landing inside that window answers `None`, which is exactly
    /// why a re-observation may never overwrite a group that was already derived.
    #[test]
    fn a_walk_that_lands_while_the_node_is_detached_answers_none() {
        let tree = SysfsTree::new("detached-node");
        let interface = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &interface);
        let camera = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1");

        assert_eq!(tree.group_of(&camera).as_deref(), Some("usb:5-1"));
        tree.detach_video_node("video1");
        assert_eq!(
            tree.group_of(&camera),
            None,
            "the walk has no class entry to start from and cannot answer"
        );
    }

    /// Replug stability, the ENGINE-side claim behind Auto audio's join: a device
    /// that leaves the bus and returns on the SAME port derives the IDENTICAL key,
    /// so a join formed before the replug is the same join after it. The key is
    /// pure topology, so this holds without any record surviving the gap — which is
    /// what makes carrying a group forward across a re-observation safe rather than
    /// merely convenient.
    #[test]
    fn a_replug_at_the_same_port_yields_the_identical_group_key() {
        let tree = SysfsTree::new("replug");
        let camera = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1");
        let audio = alsa_device("Pocket3", "hw:1,0");

        let video_if = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        let audio_if = tree.usb_interface("5-1", "5-1:3.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &video_if);
        tree.sound_card(1, "Pocket3", &audio_if);
        let before = (tree.group_of(&camera), tree.group_of(&audio));
        assert!(same_physical_group(
            before.0.as_deref(),
            before.1.as_deref()
        ));

        tree.detach_video_node("video1");
        // Back on the same port: the kernel rebuilds the very same topology token.
        let video_if = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &video_if);

        assert_eq!(
            (tree.group_of(&camera), tree.group_of(&audio)),
            before,
            "a replug into the same port must not move either personality's group"
        );
    }

    #[test]
    fn the_same_tree_yields_the_same_key_across_runs() {
        let tree = SysfsTree::new("stability");
        let interface = tree.usb_interface("5-1", "5-1:1.0", Some(PLACEHOLDER_SERIAL));
        tree.video_node("video1", &interface);
        let camera = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1");

        // Same hardware, same tree, repeated enumeration: a group id that drifted
        // between runs would make every grouping decision a coin flip.
        let first = tree.identity_of(&camera);
        assert_eq!(first, tree.identity_of(&camera));
        assert_eq!(first, tree.identity_of(&camera));
    }
}
