//! Detection and bounded recovery for **driver-bound-node-absent** capture
//! devices (Task 41).
//!
//! The state: a USB device is still enumerated, at least one of its interfaces is
//! still bound to `uvcvideo`, and yet it exposes no `/dev/video*` node. Observed
//! once on a RØDE capture device in device-quality-wave3 (`root-cause-verdict.md`
//! §6b) and not reproduced in two targeted re-tests, so it is treated here as a
//! *possible* state to survive rather than a confirmed trigger.
//!
//! Why the existing instrumentation is blind to it: the wave3 rig watched driver
//! symlinks only, and the driver symlink is **present** in this state — that is
//! precisely what makes it a half-wedge rather than a detach. The registry is
//! equally blind, because GStreamer reports devices by node and there is no node.
//! Detection therefore has to come from the USB side, which is what
//! [`scan_usb_video`] does.
//!
//! Two things this module must never do:
//!
//!   * **Fire on a libuvc-held device.** While libuvc holds a UVC camera its
//!     v4l2 node is *supposed* to be gone. Structurally such a device fails the
//!     predicate anyway (its interfaces are bound to `usbfs`, not `uvcvideo`),
//!     but callers pass their held set to [`NodeLossWatch::observe`] as an
//!     explicit second guard — a silent predicate change must not turn into a
//!     re-probe of a device that is working perfectly.
//!   * **Loop.** Recovery is one-shot per device per observation
//!     ([`NodeLossWatch`] never returns the same key twice), because the
//!     mechanism is a logical disconnect and re-running it on a device that
//!     genuinely died would flap the bus forever.
//!
//! Recovery uses the **device-level** `authorized` attribute. This is deliberately
//! NOT the port-level knob that device-platform-wave4 todo 9 landed on: todo 9's
//! terminal state has no USB device object at all, so only `usbN-portM/disable`
//! exists there. Here the device object is still present (its driver is bound),
//! so `/sys/bus/usb/devices/<busN-portM>/authorized` exists and a `0`→`1` toggle
//! is a logical disconnect + re-enumerate. Verified present on the board:
//! `/sys/bus/usb/devices/6-1.3/authorized` = `1`. Same mechanism as todo 11's
//! rung, different precondition, different home.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::reconnect::Clock;

/// The real sysfs root. Every function here takes a root so tests can present a
/// synthetic tree — the only way to exercise a state that cannot be induced on
/// demand.
pub const SYSFS_ROOT: &str = "/";

/// The kernel driver whose presence, together with an absent node, defines the
/// fault. A device bound to `usbfs` is libuvc's and is not our business.
const UVC_DRIVER: &str = "uvcvideo";

/// How long the predicate must hold continuously before it counts as a fault.
///
/// A UVC device legitimately has no node for a fraction of a second while
/// `uvcvideo` probes it, and libuvc's release → kernel-reattach handoff is
/// likewise sub-second. 15 s is far above both and far below any operator's
/// patience. It is NOT todo 9's 90–120 s bound: that one had to outlive a
/// specific 40 s device-side retry timer, which has no analogue here.
pub const DEFAULT_OBSERVATION_WINDOW: Duration = Duration::from_secs(15);

/// How long to wait for the device to come back after the re-probe before
/// declaring it unrecoverable.
pub const DEFAULT_REENUMERATION_BOUND: Duration = Duration::from_secs(5);

/// Poll cadence while waiting for re-enumeration.
const REENUMERATION_POLL: Duration = Duration::from_millis(250);

/// The identity a recovered device must still present. Vendor/product/serial
/// only — deliberately NOT the bus address, which a re-enumeration is allowed to
/// change.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsbIdentity {
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub serial: Option<String>,
}

/// One USB device as seen from the bus side, with the two facts the predicate
/// needs: which of its interfaces `uvcvideo` has claimed, and which v4l2 nodes it
/// actually exposes.
#[derive(Debug, Clone)]
pub struct UsbVideoDevice {
    /// The sysfs device name, e.g. `10-1` — also the physical-group token.
    pub key: String,
    pub usb_dir: PathBuf,
    pub identity: UsbIdentity,
    pub uvc_interfaces: Vec<String>,
    pub video_nodes: Vec<String>,
}

impl UsbVideoDevice {
    /// The fault predicate: a driver is bound and yet no node exists.
    #[must_use]
    pub fn driver_bound_node_absent(&self) -> bool {
        !self.uvc_interfaces.is_empty() && self.video_nodes.is_empty()
    }

    /// The `physical_group_id` form used across the source layer (`usb:<key>`),
    /// so a caller can match this against held [`DiscoveredDevice`]s without
    /// re-deriving the key format.
    ///
    /// [`DiscoveredDevice`]: super::device::DiscoveredDevice
    #[must_use]
    pub fn physical_group_id(&self) -> String {
        format!("usb:{}", self.key.to_ascii_lowercase())
    }
}

/// What became of a device that tripped the predicate. The IPC layer maps the
/// failing variants onto the `capture_unrecoverable` wire reasons; keeping the
/// enum here preserves the core/IPC decoupling the rest of the engine follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeLossOutcome {
    /// The device came back with the same identity and a video node.
    Recovered,
    /// The re-probe is disabled, so nothing was attempted.
    ReprobeDisabled,
    /// The device never reappeared within the bound.
    NoReenumeration,
    /// Something came back, but it is not the same device.
    IdentityChanged,
    /// The same device came back, still with no node.
    NodeStillAbsent,
    /// The `authorized` attribute could not be written.
    ReprobeUnavailable,
}

impl NodeLossOutcome {
    #[must_use]
    pub fn recovered(self) -> bool {
        matches!(self, Self::Recovered)
    }
}

/// Walk the USB bus and report every device that has at least one `uvcvideo`
/// interface, together with the v4l2 nodes it exposes.
///
/// A UVC camera presents two interfaces (VideoControl + VideoStreaming), both
/// bound to `uvcvideo`, with the node hanging off only one of them — so the
/// predicate is evaluated per *device*, never per interface.
#[must_use]
pub fn scan_usb_video(root: &Path) -> Vec<UsbVideoDevice> {
    let bus = root.join("sys/bus/usb/devices");
    let Ok(entries) = std::fs::read_dir(&bus) else {
        return Vec::new();
    };

    let mut devices: BTreeMap<String, UsbVideoDevice> = BTreeMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // `B-P:C.I` is an interface; `B-P` is the device it belongs to.
        let Some((device_key, _)) = name.split_once(':') else {
            continue;
        };
        if driver_of(&entry.path()).as_deref() != Some(UVC_DRIVER) {
            continue;
        }
        let usb_dir = bus.join(device_key);
        let record = devices
            .entry(device_key.to_string())
            .or_insert_with(|| UsbVideoDevice {
                key: device_key.to_string(),
                identity: read_identity(&usb_dir),
                usb_dir,
                uvc_interfaces: Vec::new(),
                video_nodes: Vec::new(),
            });
        record.uvc_interfaces.push(name.clone());
        record.video_nodes.extend(video_nodes_under(&entry.path()));
    }

    for device in devices.values_mut() {
        device.uvc_interfaces.sort();
        device.video_nodes.sort();
        device.video_nodes.dedup();
    }
    devices.into_values().collect()
}

fn driver_of(interface_dir: &Path) -> Option<String> {
    std::fs::read_link(interface_dir.join("driver"))
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

fn video_nodes_under(interface_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(interface_dir.join("video4linux")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| {
            name.strip_prefix("video")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect()
}

fn read_identity(usb_dir: &Path) -> UsbIdentity {
    UsbIdentity {
        vendor_id: read_attr(usb_dir, "idVendor"),
        product_id: read_attr(usb_dir, "idProduct"),
        serial: read_attr(usb_dir, "serial"),
    }
}

fn read_attr(dir: &Path, attr: &str) -> Option<String> {
    let value = std::fs::read_to_string(dir.join(attr)).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Tracks how long each device has held the fault predicate, and guarantees that
/// a device is reported at most once.
#[derive(Debug)]
pub struct NodeLossWatch {
    since: BTreeMap<String, Instant>,
    reported: BTreeSet<String>,
    window: Duration,
}

impl Default for NodeLossWatch {
    fn default() -> Self {
        Self::new(DEFAULT_OBSERVATION_WINDOW)
    }
}

impl NodeLossWatch {
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self {
            since: BTreeMap::new(),
            reported: BTreeSet::new(),
            window,
        }
    }

    /// Feed one scan. Returns the devices whose fault has now held for the full
    /// observation window and which have not been reported before.
    ///
    /// `held_group_ids` is the caller's set of libuvc-held
    /// `physical_group_id`s; those devices are skipped outright.
    pub fn observe(
        &mut self,
        scanned: &[UsbVideoDevice],
        held_group_ids: &BTreeSet<String>,
        now: Instant,
    ) -> Vec<UsbVideoDevice> {
        let faulted: BTreeSet<String> = scanned
            .iter()
            .filter(|d| d.driver_bound_node_absent())
            .filter(|d| !held_group_ids.contains(&d.physical_group_id()))
            .map(|d| d.key.clone())
            .collect();

        // A device that recovered (or vanished) clears its timer AND its one-shot
        // guard: a fault that returns after a genuine recovery is a new fault.
        self.since.retain(|key, _| faulted.contains(key));
        self.reported.retain(|key| faulted.contains(key));

        let mut due = Vec::new();
        for device in scanned {
            if !faulted.contains(&device.key) {
                continue;
            }
            let since = *self.since.entry(device.key.clone()).or_insert(now);
            if now.saturating_duration_since(since) >= self.window
                && self.reported.insert(device.key.clone())
            {
                due.push(device.clone());
            }
        }
        due
    }
}

/// Write the device-level `authorized` toggle: `0` (logical disconnect) then `1`
/// (re-enumerate).
///
/// # Errors
/// Returns the io error if either write fails — typically `EACCES` (not root) or
/// `ENOENT` (the attribute does not exist on this kernel/device).
pub fn toggle_authorized(device: &UsbVideoDevice) -> std::io::Result<()> {
    let attr = device.usb_dir.join("authorized");
    std::fs::write(&attr, b"0")?;
    std::fs::write(&attr, b"1")
}

/// Decide what a post-re-probe scan means for a device that was faulted.
///
/// Split out from the polling loop so the whole decision table is unit-testable
/// without a real bus, a real clock, or a reproducible fault.
#[must_use]
pub fn classify_reenumeration(
    before: &UsbIdentity,
    after: Option<&UsbVideoDevice>,
) -> NodeLossOutcome {
    match after {
        None => NodeLossOutcome::NoReenumeration,
        Some(device) if &device.identity != before => NodeLossOutcome::IdentityChanged,
        Some(device) if device.video_nodes.is_empty() => NodeLossOutcome::NodeStillAbsent,
        Some(_) => NodeLossOutcome::Recovered,
    }
}

/// Run the bounded one-shot recovery for one faulted device.
///
/// `enabled` is the config gate. When it is false NOTHING is written to sysfs and
/// the caller still gets a typed outcome, so the fault is surfaced honestly on a
/// board where the mechanism has not yet been proven.
pub fn recover<C: Clock>(
    root: &Path,
    device: &UsbVideoDevice,
    enabled: bool,
    bound: Duration,
    clock: &C,
) -> NodeLossOutcome {
    if !enabled {
        return NodeLossOutcome::ReprobeDisabled;
    }
    if toggle_authorized(device).is_err() {
        return NodeLossOutcome::ReprobeUnavailable;
    }

    let deadline = Instant::now() + bound;
    loop {
        clock.sleep(REENUMERATION_POLL);
        let scanned = scan_usb_video(root);
        let after = scanned.iter().find(|d| d.key == device.key);
        let outcome = classify_reenumeration(&device.identity, after);
        if outcome.recovered() || Instant::now() >= deadline {
            return outcome;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct NoSleep;
    impl Clock for NoSleep {
        fn sleep(&self, _dur: Duration) {}
    }

    /// Builds a synthetic sysfs tree. This is the fault-injection seam: the target
    /// predicate (driver bound AND node absent) cannot be induced on demand on real
    /// hardware — a sysfs unbind REMOVES the bound condition and so produces a
    /// different state — so the logic is pinned against a presented tree instead.
    struct FakeSysfs {
        root: PathBuf,
    }

    impl FakeSysfs {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "cerastream-nodeloss-{tag}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("sys/bus/usb/devices")).unwrap();
            fs::create_dir_all(root.join("sys/bus/usb/drivers/uvcvideo")).unwrap();
            fs::create_dir_all(root.join("sys/bus/usb/drivers/usbfs")).unwrap();
            Self { root }
        }

        fn devices(&self) -> PathBuf {
            self.root.join("sys/bus/usb/devices")
        }

        fn add_device(&self, key: &str, vid: &str, pid: &str, serial: &str) {
            let dir = self.devices().join(key);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("idVendor"), vid).unwrap();
            fs::write(dir.join("idProduct"), pid).unwrap();
            fs::write(dir.join("serial"), serial).unwrap();
            fs::write(dir.join("authorized"), "1").unwrap();
        }

        fn add_interface(&self, key: &str, iface: &str, driver: &str, nodes: &[&str]) {
            let dir = self.devices().join(format!("{key}:{iface}"));
            fs::create_dir_all(&dir).unwrap();
            if !dir.join("driver").exists() {
                std::os::unix::fs::symlink(
                    self.root.join("sys/bus/usb/drivers").join(driver),
                    dir.join("driver"),
                )
                .unwrap();
            }
            for node in nodes {
                fs::create_dir_all(dir.join("video4linux").join(node)).unwrap();
            }
        }

        fn drop_nodes(&self, key: &str, iface: &str) {
            let dir = self
                .devices()
                .join(format!("{key}:{iface}"))
                .join("video4linux");
            let _ = fs::remove_dir_all(dir);
        }
    }

    impl Drop for FakeSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn healthy_camera(fs: &FakeSysfs, key: &str) {
        fs.add_device(key, "19f7", "0003", "RODE-1234");
        fs.add_interface(key, "1.0", "uvcvideo", &["video3"]);
        fs.add_interface(key, "1.1", "uvcvideo", &[]);
    }

    #[test]
    fn healthy_uvc_device_does_not_trip_the_predicate() {
        let sysfs = FakeSysfs::new("healthy");
        healthy_camera(&sysfs, "10-1");

        let scanned = scan_usb_video(&sysfs.root);
        assert_eq!(scanned.len(), 1, "one device, not one per interface");
        assert_eq!(scanned[0].uvc_interfaces.len(), 2);
        assert_eq!(scanned[0].video_nodes, vec!["video3".to_string()]);
        assert!(!scanned[0].driver_bound_node_absent());
    }

    #[test]
    fn fault_injection_driver_bound_node_absent_trips_the_predicate() {
        let sysfs = FakeSysfs::new("fault");
        healthy_camera(&sysfs, "10-1");
        // The exact wave3 observation: nodes gone, both interfaces still uvcvideo.
        sysfs.drop_nodes("10-1", "1.0");

        let scanned = scan_usb_video(&sysfs.root);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].uvc_interfaces.len(), 2, "driver still bound");
        assert!(scanned[0].video_nodes.is_empty(), "node absent");
        assert!(scanned[0].driver_bound_node_absent());
    }

    #[test]
    fn a_libuvc_held_device_is_invisible_to_the_scan() {
        let sysfs = FakeSysfs::new("held");
        sysfs.add_device("10-1", "19f7", "0003", "RODE-1234");
        // libuvc detaches uvcvideo and claims the interfaces through usbfs, so the
        // node is legitimately gone. Nothing here may be re-probed.
        sysfs.add_interface("10-1", "1.0", "usbfs", &[]);
        sysfs.add_interface("10-1", "1.1", "usbfs", &[]);

        assert!(
            scan_usb_video(&sysfs.root).is_empty(),
            "a usbfs-claimed device must not even appear as a candidate"
        );
    }

    #[test]
    fn an_explicitly_held_device_is_skipped_even_if_it_trips_the_predicate() {
        let sysfs = FakeSysfs::new("held-guard");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let scanned = scan_usb_video(&sysfs.root);
        assert!(scanned[0].driver_bound_node_absent(), "precondition");

        let held: BTreeSet<String> = ["usb:10-1".to_string()].into_iter().collect();
        let mut watch = NodeLossWatch::new(Duration::ZERO);
        assert!(
            watch.observe(&scanned, &held, Instant::now()).is_empty(),
            "the held-set guard must veto a device the predicate flagged"
        );
    }

    #[test]
    fn the_fault_must_hold_for_the_whole_window_and_reports_once() {
        let sysfs = FakeSysfs::new("window");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let scanned = scan_usb_video(&sysfs.root);

        let window = Duration::from_secs(15);
        let mut watch = NodeLossWatch::new(window);
        let held = BTreeSet::new();
        let t0 = Instant::now();

        assert!(watch.observe(&scanned, &held, t0).is_empty(), "first sight");
        assert!(
            watch
                .observe(
                    &scanned,
                    &held,
                    (t0 + window)
                        .checked_sub(Duration::from_millis(1))
                        .expect("the observation window exceeds one millisecond"),
                )
                .is_empty(),
            "must not fire one millisecond early"
        );
        assert_eq!(
            watch.observe(&scanned, &held, t0 + window).len(),
            1,
            "fires once the window is fully elapsed"
        );
        assert!(
            watch.observe(&scanned, &held, t0 + window * 10).is_empty(),
            "one-shot: a still-faulted device is never reported twice"
        );
    }

    #[test]
    fn a_transient_absence_never_fires() {
        let sysfs = FakeSysfs::new("transient");
        healthy_camera(&sysfs, "10-1");
        let window = Duration::from_secs(15);
        let mut watch = NodeLossWatch::new(window);
        let held = BTreeSet::new();
        let t0 = Instant::now();

        sysfs.drop_nodes("10-1", "1.0");
        assert!(watch
            .observe(&scan_usb_video(&sysfs.root), &held, t0)
            .is_empty());

        // The node comes back a second later, as it does during a driver probe.
        sysfs.add_interface("10-1", "1.0", "uvcvideo", &["video3"]);
        assert!(watch
            .observe(
                &scan_usb_video(&sysfs.root),
                &held,
                t0 + Duration::from_secs(1)
            )
            .is_empty());

        // Even long past the original window, the timer restarted.
        assert!(
            watch
                .observe(&scan_usb_video(&sysfs.root), &held, t0 + window * 2)
                .is_empty(),
            "a recovered device must not fire on a stale timer"
        );
    }

    #[test]
    fn recovery_is_not_attempted_when_disabled_and_writes_nothing() {
        let sysfs = FakeSysfs::new("disabled");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let device = scan_usb_video(&sysfs.root).remove(0);

        let outcome = recover(
            &sysfs.root,
            &device,
            false,
            DEFAULT_REENUMERATION_BOUND,
            &NoSleep,
        );
        assert_eq!(outcome, NodeLossOutcome::ReprobeDisabled);
        assert_eq!(
            fs::read_to_string(device.usb_dir.join("authorized")).unwrap(),
            "1",
            "a disabled re-probe must not touch sysfs at all"
        );
    }

    #[test]
    fn recovery_toggles_authorized_and_reports_no_reenumeration_when_nothing_returns() {
        let sysfs = FakeSysfs::new("gone");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let device = scan_usb_video(&sysfs.root).remove(0);

        // The toggle "succeeds" against the fake tree, then the device vanishes.
        let _ = fs::remove_dir_all(sysfs.devices().join("10-1:1.0"));
        let _ = fs::remove_dir_all(sysfs.devices().join("10-1:1.1"));

        let outcome = recover(
            &sysfs.root,
            &device,
            true,
            Duration::from_millis(1),
            &NoSleep,
        );
        assert_eq!(outcome, NodeLossOutcome::NoReenumeration);
        assert_eq!(
            fs::read_to_string(device.usb_dir.join("authorized")).unwrap(),
            "1",
            "the toggle must leave the device authorized, not deauthorized"
        );
    }

    #[test]
    fn recovery_succeeds_when_the_same_device_comes_back_with_a_node() {
        let sysfs = FakeSysfs::new("recovered");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let device = scan_usb_video(&sysfs.root).remove(0);
        assert!(device.driver_bound_node_absent(), "precondition");

        sysfs.add_interface("10-1", "1.0", "uvcvideo", &["video3"]);
        let outcome = recover(
            &sysfs.root,
            &device,
            true,
            DEFAULT_REENUMERATION_BOUND,
            &NoSleep,
        );
        assert_eq!(outcome, NodeLossOutcome::Recovered);
    }

    #[test]
    fn reenumeration_barrier_rejects_a_different_device() {
        let before = UsbIdentity {
            vendor_id: Some("19f7".into()),
            product_id: Some("0003".into()),
            serial: Some("RODE-1234".into()),
        };
        let sysfs = FakeSysfs::new("swapped");
        sysfs.add_device("10-1", "19f7", "0003", "RODE-9999");
        sysfs.add_interface("10-1", "1.0", "uvcvideo", &["video3"]);
        let after = scan_usb_video(&sysfs.root).remove(0);

        assert_eq!(
            classify_reenumeration(&before, Some(&after)),
            NodeLossOutcome::IdentityChanged,
            "a different serial on the same port must never count as recovery"
        );
    }

    #[test]
    fn reenumeration_barrier_rejects_a_return_without_a_node() {
        let sysfs = FakeSysfs::new("nodeless");
        healthy_camera(&sysfs, "10-1");
        sysfs.drop_nodes("10-1", "1.0");
        let device = scan_usb_video(&sysfs.root).remove(0);

        assert_eq!(
            classify_reenumeration(&device.identity, Some(&device)),
            NodeLossOutcome::NodeStillAbsent
        );
        assert_eq!(
            classify_reenumeration(&device.identity, None),
            NodeLossOutcome::NoReenumeration
        );
    }
}
