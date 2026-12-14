//! Live capture-MODE switch arbitration (Todo 18).
//!
//! `change-config` replaces the session for every other field by tearing the old
//! one down and building a new one. A MODE switch cannot simply reuse that, because
//! the two families do not open the same object:
//!
//!   * `uvc_h264` / `uvc_h265` drive the camera through **libuvc**, which detaches
//!     the kernel `uvcvideo` driver — so the device's `/dev/videoN` node DOES NOT
//!     EXIST for the whole life of that leg (`super::held_devices`).
//!   * `mjpeg` is a **v4l2** leg: it opens exactly that absent node.
//!
//! So a libuvc→mjpeg switch that builds the new leg before the old one is fully
//! released opens a path that is not there, and the operator is told the camera
//! disappeared — on a camera that is present and working. The plan's QA scenario
//! calls that out explicitly, and it is why this is a TRANSACTION rather than a
//! parameter change.
//!
//! Ordering alone is still not enough. `uvc_close()` returning does not mean the
//! node is back: the kernel re-probes asynchronously, and the node can return under
//! a DIFFERENT number (the lowest free `videoN` minor at probe time). Re-opening
//! the remembered path would then fail — or, far worse, open a different camera.
//!
//! The transaction is therefore:
//!
//! ```text
//!   release libuvc hold  →  re-enumeration barrier  →  open the FRESH node
//!        (teardown)          (bounded; identity-        (v4l2 mjpeg leg)
//!                             matched, not path-
//!                             matched)
//!                                   │
//!                              timed out / wrong device
//!                                   │
//!                              rollback to the previous mode, honestly
//! ```
//!
//! The barrier itself is [`cerastream_core::sources::mode_barrier`]; this module is
//! the engine-side policy that decides WHEN one is required and what its failure
//! means. Both halves are pure and fixture-tested — the state cannot be induced on
//! demand against real hardware.

use cerastream_core::sources::reconnect::{Clock, RealClock};
use cerastream_core::sources::{
    await_v4l2_node, BarrierOutcome, DiscoveredDevice, UsbIdentity, DEFAULT_MODE_BARRIER_BOUND,
};

use super::super::devices::CaptureFamily;

#[cfg(test)]
#[path = "capture_clear_tests.rs"]
mod capture_clear_tests;

/// Whether a capture family drives its device through libuvc (and so holds the
/// v4l2 node hostage for the leg's lifetime).
///
/// The family-level twin of `held_devices::releases_v4l2_node`, which answers the
/// same question for an already-resolved `InputKind`. Stated here in terms of the
/// FAMILY because a mode switch is decided before any leg is built.
#[must_use]
pub(crate) fn family_holds_node(family: CaptureFamily) -> bool {
    matches!(family, CaptureFamily::UvcH265 | CaptureFamily::UvcH264)
}

/// What a mode switch must do before the new leg may open its device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModeSwitchPlan {
    /// Nothing special: the ordinary teardown → rebuild path is safe. Either the
    /// mode did not change, or neither side needs a node the other is holding.
    Direct,
    /// The outgoing leg holds the v4l2 node through libuvc and the incoming leg
    /// needs that node. The hold must be released and the node's RETURN proven
    /// before the new leg opens it.
    ReleaseThenBarrier,
}

/// Decide the arbitration a switch from `from` to `to` requires.
///
/// Only ONE direction needs the barrier: libuvc-held → v4l2. The reverse
/// (v4l2 → libuvc) is safe under the plain teardown, because libuvc claims the USB
/// device through `usbfs` and does not wait on a node existing — the v4l2 leg
/// merely has to have closed its fd, which the bounded teardown already proves.
#[must_use]
pub(crate) fn plan_mode_switch(
    from: Option<CaptureFamily>,
    to: Option<CaptureFamily>,
) -> ModeSwitchPlan {
    let (Some(from), Some(to)) = (from, to) else {
        return ModeSwitchPlan::Direct;
    };
    if from == to {
        return ModeSwitchPlan::Direct;
    }
    if family_holds_node(from) && !family_holds_node(to) {
        ModeSwitchPlan::ReleaseThenBarrier
    } else {
        ModeSwitchPlan::Direct
    }
}

/// The stable USB identity of a discovered device, for identity-matched (never
/// path-matched) re-enumeration. `None` when the device carries no USB identity —
/// a non-USB source, which never needs this barrier.
#[must_use]
pub(crate) fn usb_identity_of(device: &DiscoveredDevice) -> Option<UsbIdentity> {
    let hints = &device.platform_hints;
    let identity = UsbIdentity {
        vendor_id: hints.vendor_id.clone().map(|v| normalize_usb_id(&v)),
        product_id: hints.product_id.clone().map(|v| normalize_usb_id(&v)),
        serial: device.hardware_serial.clone(),
    };
    (identity.vendor_id.is_some() && identity.product_id.is_some()).then_some(identity)
}

/// Normalize a USB id to the bare lowercase hex sysfs reports (`idVendor` = `2ca3`),
/// accepting the `0x`-prefixed form GStreamer's hints sometimes carry.
fn normalize_usb_id(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .to_ascii_lowercase()
}

/// Run the re-enumeration barrier for a released device and report the node the
/// incoming v4l2 leg must open.
///
/// The caller MUST have completed the teardown that releases the libuvc hold — the
/// barrier only observes.
pub(crate) fn await_mode_switch_node(identity: &UsbIdentity, port: Option<&str>) -> BarrierOutcome {
    await_mode_switch_node_with(
        std::path::Path::new(cerastream_core::sources::node_loss::SYSFS_ROOT),
        identity,
        port,
        DEFAULT_MODE_BARRIER_BOUND,
        &RealClock,
    )
}

/// [`await_mode_switch_node`] with the sysfs root, bound and clock injected, so the
/// whole transaction is drivable against a synthetic tree.
pub(crate) fn await_mode_switch_node_with<C: Clock>(
    root: &std::path::Path,
    identity: &UsbIdentity,
    port: Option<&str>,
    bound: std::time::Duration,
    clock: &C,
) -> BarrierOutcome {
    await_v4l2_node(root, identity, port, bound, clock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::sources::PlatformHints;

    #[test]
    fn a_libuvc_to_v4l2_switch_requires_the_barrier() {
        assert_eq!(
            plan_mode_switch(Some(CaptureFamily::UvcH264), Some(CaptureFamily::Mjpeg)),
            ModeSwitchPlan::ReleaseThenBarrier,
            "the mjpeg leg needs the node libuvc is holding"
        );
        assert_eq!(
            plan_mode_switch(Some(CaptureFamily::UvcH265), Some(CaptureFamily::Mjpeg)),
            ModeSwitchPlan::ReleaseThenBarrier
        );
    }

    /// The reverse direction is genuinely safe: libuvc claims the USB device through
    /// usbfs and never waits on a node. Adding a barrier here would cost every
    /// mjpeg→h264 switch a pointless bus scan.
    #[test]
    fn a_v4l2_to_libuvc_switch_needs_no_barrier() {
        assert_eq!(
            plan_mode_switch(Some(CaptureFamily::Mjpeg), Some(CaptureFamily::UvcH264)),
            ModeSwitchPlan::Direct
        );
    }

    #[test]
    fn an_unchanged_mode_is_direct() {
        assert_eq!(
            plan_mode_switch(Some(CaptureFamily::UvcH264), Some(CaptureFamily::UvcH264)),
            ModeSwitchPlan::Direct
        );
    }

    /// A change that names no mode on either side is an ordinary config change —
    /// resolution, bitrate, codec. It must not pay for the barrier.
    #[test]
    fn a_change_without_modes_is_direct() {
        assert_eq!(plan_mode_switch(None, None), ModeSwitchPlan::Direct);
        assert_eq!(
            plan_mode_switch(None, Some(CaptureFamily::Mjpeg)),
            ModeSwitchPlan::Direct
        );
        assert_eq!(
            plan_mode_switch(Some(CaptureFamily::UvcH264), None),
            ModeSwitchPlan::Direct
        );
    }

    #[test]
    fn libuvc_families_hold_the_node_and_the_others_do_not() {
        assert!(family_holds_node(CaptureFamily::UvcH264));
        assert!(family_holds_node(CaptureFamily::UvcH265));
        assert!(!family_holds_node(CaptureFamily::Mjpeg));
        assert!(!family_holds_node(CaptureFamily::Raw));
    }

    fn osmo_device() -> DiscoveredDevice {
        let mut device = DiscoveredDevice::video("DJIPocket3", "/dev/video1");
        device.platform_hints = PlatformHints {
            vendor_id: Some("0x2ca3".to_string()),
            product_id: Some("0x0023".to_string()),
            ..PlatformHints::default()
        };
        device.hardware_serial = Some("123456789ABCDEF".to_string());
        device
    }

    /// The barrier matches sysfs, which writes bare lowercase hex; GStreamer hands
    /// us `0x`-prefixed ids. Without normalization every barrier would report
    /// `IdentityChanged` and no mode switch would ever succeed.
    #[test]
    fn usb_identity_is_normalized_to_the_sysfs_form() {
        let identity = usb_identity_of(&osmo_device()).expect("a USB camera has an identity");
        assert_eq!(identity.vendor_id.as_deref(), Some("2ca3"));
        assert_eq!(identity.product_id.as_deref(), Some("0023"));
        assert_eq!(identity.serial.as_deref(), Some("123456789ABCDEF"));
    }

    #[test]
    fn a_device_without_usb_ids_has_no_barrier_identity() {
        let hdmi = DiscoveredDevice::video("HDMI-RX", "/dev/video0");
        assert_eq!(
            usb_identity_of(&hdmi),
            None,
            "a non-USB source can never be identity-matched, and never needs to be"
        );
    }
}
