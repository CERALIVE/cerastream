//! The re-enumeration barrier for a live capture-MODE switch (Todo 18).
//!
//! Switching a live device from a libuvc-driven family (`uvc_h264` / `uvc_h265`)
//! to the v4l2-driven `mjpeg` family is not a plain session rebuild, because the
//! two legs do not open the same thing. `libuvch264src` drives the USB device
//! through libuvc, which DETACHES the kernel `uvcvideo` driver for the leg's whole
//! lifetime — so while the H.264 leg is up, the `/dev/videoN` node the MJPEG leg
//! needs does not exist at all (see [`crate::sources`] `held_devices` on the
//! engine side).
//!
//! Releasing the hold is necessary but NOT sufficient, and that is the whole
//! reason this module exists. `uvc_close()` returns as soon as libuvc is done; the
//! kernel then re-probes the device and re-creates its nodes ASYNCHRONOUSLY. Two
//! things follow that a naive "release, then open `/dev/video1`" gets wrong:
//!
//!   1. **There is a window with no node.** Opening immediately yields `ENOENT`,
//!      which the operator sees as "device disappeared" on a device that is
//!      physically present and fine.
//!   2. **The node may come back under a DIFFERENT number.** The kernel allocates
//!      the lowest free `videoN` minor at probe time; if anything else claimed the
//!      old number in between, the same camera returns as `/dev/video3`. Re-opening
//!      the remembered path would then either fail or — far worse — open somebody
//!      else's camera.
//!
//! The barrier therefore waits for a node belonging to the SAME PHYSICAL DEVICE
//! (matched on the stable USB identity, never on the path) and reports the FRESH
//! path it actually found. Identity is vendor/product/serial —
//! deliberately not the bus address, which a re-enumeration is allowed to change.
//!
//! Bounded and honest: on timeout the caller gets [`BarrierOutcome::Timeout`] and
//! rolls back to the previous mode rather than opening a node it cannot prove is
//! the right one.

use std::path::Path;
use std::time::{Duration, Instant};

use super::node_loss::{scan_usb_video, UsbIdentity, UsbVideoDevice};
use super::reconnect::Clock;

/// How long to wait for the released device's v4l2 node to come back.
///
/// Measured on the board (todo 18): with `uvcvideo` re-probing a DJI Osmo Pocket 3
/// after a libuvc release, the node reappeared well inside a single 100 ms poll.
/// 5 s is two orders of magnitude above that — sized for a loaded bus re-probing
/// several devices at once, not for the fast path — and still far below any
/// operator's patience for a mode switch. It is deliberately the same bound as
/// [`super::node_loss::DEFAULT_REENUMERATION_BOUND`]: both wait for exactly the
/// same kernel step (a `uvcvideo` re-probe publishing a node), so a divergence
/// between them would be an unjustified inconsistency.
pub const DEFAULT_MODE_BARRIER_BOUND: Duration = Duration::from_secs(5);

/// Poll cadence while waiting. Fast enough that the common sub-100 ms case costs
/// one tick, slow enough that a full sysfs walk per tick is negligible.
const BARRIER_POLL: Duration = Duration::from_millis(50);

/// What the barrier observed. Only [`BarrierOutcome::Resolved`] authorizes the
/// v4l2 open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarrierOutcome {
    /// The same device is back and exposes a node. Carries the FRESH node path,
    /// which may differ from the pre-release one.
    Resolved { node: String },
    /// The device never re-published a node within the bound.
    Timeout,
    /// A device is on the bus but it is not the one that was released.
    IdentityChanged,
}

impl BarrierOutcome {
    /// The resolved node path, if the barrier authorized an open.
    #[must_use]
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::Resolved { node } => Some(node),
            _ => None,
        }
    }

    /// The machine-stable reason token for a non-resolving outcome, published as
    /// the `config-change` rollback reason.
    #[must_use]
    pub const fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Resolved { .. } => None,
            Self::Timeout => Some(REASON_MODE_BARRIER_TIMEOUT),
            Self::IdentityChanged => Some(REASON_MODE_BARRIER_IDENTITY),
        }
    }
}

/// The released device did not re-publish a v4l2 node within the bound.
pub const REASON_MODE_BARRIER_TIMEOUT: &str = "mode_barrier_timeout";

/// Something came back on the bus, but not the device that was released.
pub const REASON_MODE_BARRIER_IDENTITY: &str = "mode_barrier_identity_changed";

/// Decide what one post-release scan means, given the identity of the device that
/// was released.
///
/// Split out from the polling loop so the whole decision table is unit-testable
/// without a real bus, a real clock, or a real libuvc hold. `None` means "not seen
/// yet", which is not yet a failure — only the elapsed bound makes it one.
#[must_use]
pub fn classify_barrier(
    before: &UsbIdentity,
    after: Option<&UsbVideoDevice>,
) -> Option<BarrierOutcome> {
    let device = after?;
    if &device.identity != before {
        return Some(BarrierOutcome::IdentityChanged);
    }
    let node = device.video_nodes.first()?;
    Some(BarrierOutcome::Resolved {
        node: format!("/dev/{node}"),
    })
}

/// Locate the released device in a scan by its stable USB identity — NEVER by its
/// old path or bus address, both of which a re-enumeration may change.
#[must_use]
pub fn find_by_identity<'a>(
    scanned: &'a [UsbVideoDevice],
    identity: &UsbIdentity,
) -> Option<&'a UsbVideoDevice> {
    scanned.iter().find(|d| &d.identity == identity)
}

/// Wait, bounded, for the released device to re-publish a v4l2 node, and report
/// the fresh path.
///
/// `port` is the `physical_group_id` it was released on, when it is known. Vendors
/// ship one serial on every unit of a model, so the identity alone can also name
/// another camera, whose node never left.
///
/// The caller MUST have released the libuvc hold before calling this; the barrier
/// only observes, it never releases anything itself.
pub fn await_v4l2_node<C: Clock>(
    root: &Path,
    identity: &UsbIdentity,
    port: Option<&str>,
    bound: Duration,
    clock: &C,
) -> BarrierOutcome {
    let deadline = Instant::now() + bound;
    let mut last = BarrierOutcome::Timeout;
    loop {
        let mut scanned = scan_usb_video(root);
        scanned.retain(|device| port.is_none_or(|port| device.physical_group_id() == port));
        if let Some(outcome) = classify_barrier(identity, find_by_identity(&scanned, identity)) {
            if matches!(outcome, BarrierOutcome::Resolved { .. }) {
                return outcome;
            }
            last = outcome;
        }
        if Instant::now() >= deadline {
            return last;
        }
        clock.sleep(BARRIER_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct NoSleep;
    impl Clock for NoSleep {
        fn sleep(&self, _dur: Duration) {}
    }

    /// A synthetic sysfs tree — the fault-injection seam. A libuvc release and its
    /// asynchronous kernel re-probe cannot be sequenced on demand against real
    /// hardware, so the states are presented instead.
    struct FakeSysfs {
        root: PathBuf,
    }

    impl FakeSysfs {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "cerastream-modebarrier-{tag}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("sys/bus/usb/devices")).unwrap();
            fs::create_dir_all(root.join("sys/bus/usb/drivers/uvcvideo")).unwrap();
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
        }

        fn add_interface(&self, key: &str, iface: &str, nodes: &[&str]) {
            let dir = self.devices().join(format!("{key}:{iface}"));
            fs::create_dir_all(&dir).unwrap();
            if !dir.join("driver").exists() {
                std::os::unix::fs::symlink(
                    self.root.join("sys/bus/usb/drivers/uvcvideo"),
                    dir.join("driver"),
                )
                .unwrap();
            }
            for node in nodes {
                fs::create_dir_all(dir.join("video4linux").join(node)).unwrap();
            }
        }
    }

    impl Drop for FakeSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn osmo() -> UsbIdentity {
        UsbIdentity {
            vendor_id: Some("2ca3".into()),
            product_id: Some("0023".into()),
            serial: Some("123456789ABCDEF".into()),
        }
    }

    /// The success path, and the point of the whole module: the node comes back
    /// under a DIFFERENT number and the barrier reports the fresh one. Re-opening
    /// the remembered `/dev/video1` here would open the wrong thing or fail.
    #[test]
    fn barrier_resolves_the_fresh_node_not_the_remembered_one() {
        let sysfs = FakeSysfs::new("renumber");
        sysfs.add_device("9-1", "2ca3", "0023", "123456789ABCDEF");
        sysfs.add_interface("9-1", "1.0", &["video7"]);

        let outcome = await_v4l2_node(
            &sysfs.root,
            &osmo(),
            None,
            DEFAULT_MODE_BARRIER_BOUND,
            &NoSleep,
        );
        assert_eq!(
            outcome,
            BarrierOutcome::Resolved {
                node: "/dev/video7".to_string()
            },
            "the barrier must report where the device ACTUALLY came back"
        );
        assert_eq!(outcome.node(), Some("/dev/video7"));
        assert_eq!(outcome.reason(), None);
    }

    /// A device still held (or still re-probing) publishes no node. The barrier
    /// must time out rather than authorize an open of a node that is not there.
    #[test]
    fn a_device_that_never_republishes_a_node_times_out() {
        let sysfs = FakeSysfs::new("held");
        sysfs.add_device("9-1", "2ca3", "0023", "123456789ABCDEF");
        sysfs.add_interface("9-1", "1.0", &[]);

        let outcome = await_v4l2_node(
            &sysfs.root,
            &osmo(),
            None,
            Duration::from_millis(1),
            &NoSleep,
        );
        assert_eq!(outcome, BarrierOutcome::Timeout);
        assert_eq!(outcome.node(), None, "a timeout authorizes no open");
        assert_eq!(outcome.reason(), Some(REASON_MODE_BARRIER_TIMEOUT));
    }

    #[test]
    fn an_empty_bus_times_out_rather_than_resolving() {
        let sysfs = FakeSysfs::new("empty");
        let outcome = await_v4l2_node(
            &sysfs.root,
            &osmo(),
            None,
            Duration::from_millis(1),
            &NoSleep,
        );
        assert_eq!(outcome, BarrierOutcome::Timeout);
    }

    /// Both units report the model's placeholder serial. The other one never left,
    /// so its node is there first and must not stand in for the released one.
    #[test]
    fn another_unit_of_the_model_never_satisfies_the_barrier() {
        let sysfs = FakeSysfs::new("twins");
        for (port, nodes) in [("9-1", &["video1"][..]), ("9-2", &[][..])] {
            sysfs.add_device(port, "2ca3", "0023", "123456789ABCDEF");
            sysfs.add_interface(port, "1.0", nodes);
        }
        let released =
            |bound| await_v4l2_node(&sysfs.root, &osmo(), Some("usb:9-2"), bound, &NoSleep);
        assert_eq!(released(Duration::ZERO), BarrierOutcome::Timeout);

        sysfs.add_interface("9-2", "1.0", &["video3"]);
        assert_eq!(
            released(DEFAULT_MODE_BARRIER_BOUND).node(),
            Some("/dev/video3")
        );
    }

    /// The identity guard: the operator swapped cameras during the switch. Matching
    /// on the path would have handed the MJPEG leg a stranger's camera.
    #[test]
    fn a_different_device_on_the_same_port_is_never_accepted() {
        let sysfs = FakeSysfs::new("swapped");
        sysfs.add_device("9-1", "2ca3", "0023", "SOMEONE-ELSE");
        sysfs.add_interface("9-1", "1.0", &["video1"]);

        let scanned = scan_usb_video(&sysfs.root);
        let stranger = &scanned[0];
        assert_eq!(
            classify_barrier(&osmo(), Some(stranger)),
            Some(BarrierOutcome::IdentityChanged),
            "a different serial must never satisfy the barrier"
        );
        assert_eq!(
            BarrierOutcome::IdentityChanged.reason(),
            Some(REASON_MODE_BARRIER_IDENTITY)
        );
    }

    #[test]
    fn not_seen_yet_is_not_a_verdict() {
        assert_eq!(
            classify_barrier(&osmo(), None),
            None,
            "an absent device is 'keep waiting', never a terminal outcome"
        );
    }

    /// Identity is vendor/product/serial ONLY. A re-enumeration legitimately moves
    /// a device to a new bus address, and that must not read as a different device.
    #[test]
    fn a_new_bus_address_still_matches_the_same_device() {
        let sysfs = FakeSysfs::new("moved");
        sysfs.add_device("9-4", "2ca3", "0023", "123456789ABCDEF");
        sysfs.add_interface("9-4", "1.0", &["video2"]);

        let scanned = scan_usb_video(&sysfs.root);
        let found = find_by_identity(&scanned, &osmo()).expect("matched on identity, not address");
        assert_eq!(found.key, "9-4");
        assert_eq!(
            classify_barrier(&osmo(), Some(found)),
            Some(BarrierOutcome::Resolved {
                node: "/dev/video2".to_string()
            })
        );
    }
}
