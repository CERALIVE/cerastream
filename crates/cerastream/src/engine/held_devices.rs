//! Devices this engine currently holds open through libuvc, whose v4l2 node is
//! therefore legitimately absent from the hotplug registry.
//!
//! `libuvch264src` does not read `/dev/videoN` — it drives the USB device through
//! libuvc, which detaches the kernel `uvcvideo` driver for the whole session (see
//! `AGENTS.md` "UVC DEVICE SELECTION"). The node consequently DISAPPEARS the
//! moment the leg opens the camera, and `GstDeviceMonitor` reports that as a
//! device removal — indistinguishable, to the registry, from an unplug.
//!
//! That is a self-inflicted absence, and reading it as a disconnect cost the
//! operator the source twice over: `capture_rebind_tick` tore the leg down as
//! "device vanished mid-stream" seconds after `start` (so the stream failed over
//! to another input), and `list-devices` dropped the camera entirely (so CeraUI
//! showed it as `Lost` / "Device disconnected" while it was in fact streaming).
//!
//! The correct authority for a libuvc-driven leg is the ELEMENT, not the v4l2
//! registry: only the element holds the device, so only its bus error can report
//! a real disconnect — and that path already exists
//! (`capture_rebind::bus_error`). This module is the seam that keeps the registry
//! from overruling it.
//!
//! Scope is deliberately narrow: the suppression lasts exactly as long as the leg
//! does. It is keyed on the leg's own resolved [`InputKind`], never on a vendor,
//! product or model, and a device with NO live leg is reported lost exactly as
//! before — so a genuine unplug of the same camera while it is idle still
//! surfaces immediately.

use cerastream_core::sources::{carry_physical_identity, DiscoveredDevice, InputKind};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::ListDevicesResult;

use super::capture::{capture_intent_for_device, resolve_input_kind_in_mode, CaptureLegBuild};
use super::devices::map_devices;
use super::{Engine, Leg, Session};

/// Whether a capture leg of this kind drives its device through libuvc, and so
/// releases the v4l2 node for the leg's whole lifetime.
///
/// Every other capture family (`HdmiV4l2`, `Mjpeg`, `Camlink`) opens
/// `/dev/videoN` directly and keeps the node alive, so its absence IS a real
/// disconnect for them.
pub(crate) fn releases_v4l2_node(kind: &InputKind) -> bool {
    matches!(kind, InputKind::UvcH264 { .. } | InputKind::UvcH265 { .. })
}

/// The [`InputKind`] one device resolves to under a build context — the same
/// resolution `capture_leg_spec` performs, factored out so this module can ask
/// what a leg will actually DRIVE the device with (v4l2 node vs libuvc) without
/// rebuilding its spec. Pure.
pub(crate) fn leg_input_kind(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Result<InputKind, EngineError> {
    let intent = capture_intent_for_device(build.intent, build.selected, device);
    resolve_input_kind_in_mode(
        intent,
        device,
        build.overrides,
        build.video,
        build.mode_for(device),
    )
}

/// The snapshot a leg for `device` should hold, when realizing it under `build`
/// means driving the device through libuvc.
///
/// Best-effort by design: a device whose [`InputKind`] cannot be resolved holds
/// nothing. Claiming to hold a device whose leg then fails to build would keep a
/// genuinely absent device listed for the rest of the session, which is the very
/// failure mode this module exists to avoid; the realize path surfaces that error
/// on its own.
pub(crate) fn held_for(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Option<Box<DiscoveredDevice>> {
    leg_input_kind(build, device)
        .ok()
        .filter(releases_v4l2_node)
        .map(|_| Box::new(device.clone()))
}

impl Session {
    /// Every device this session currently holds open through libuvc. Derived
    /// from the live legs, so it can never outlive them.
    pub(super) fn held_devices(&self) -> Vec<DiscoveredDevice> {
        self.legs
            .iter()
            .filter_map(|leg: &Leg| leg.held_device.as_deref().cloned())
            .collect()
    }
}

impl Engine {
    /// The whole `list-devices` projection: the registry snapshot PLUS the devices
    /// this engine holds open through libuvc, whose v4l2 node the registry
    /// therefore cannot see. Dropping the held ones is what made CeraUI badge a
    /// camera `Lost` while the engine was streaming from it.
    pub(crate) fn list_devices_result(&self) -> ListDevicesResult {
        let present: Vec<DiscoveredDevice> = {
            let registry = self.device_registry_guard();
            registry.list().into_iter().cloned().collect()
        };
        let mut held = self
            .inner
            .lock()
            .session
            .as_ref()
            .map(Session::held_devices)
            .unwrap_or_default();
        // The IDLE preview opens a capture device too, and for a libuvc family it
        // detaches `uvcvideo` exactly like a streaming leg does. It is not a
        // `Session` leg, so `Session::held_devices` cannot see it — without this
        // the camera vanished from `list-devices` for as long as its own preview
        // was on screen, and CeraUI dropped the row.
        held.extend(self.preview_leg.held_device());
        ListDevicesResult {
            devices: map_devices(&merge_held(present, &held)),
        }
    }
}

/// The registry's view of present capture devices, plus the devices this engine
/// itself is holding open through libuvc.
///
/// The registry entry wins on a collision: while a device is held its node is
/// normally gone, but a re-enumeration can bring a node back under the same id
/// mid-session and the fresher record is the registry's.
///
/// Fresher is not more complete, though. That re-enumeration ran while libuvc
/// still had the `uvcvideo` driver detached, so its physical-group walk had no
/// class entry to start from and answered `None` — and letting that win erases
/// the group of the very camera the engine is streaming from, unbinding Auto
/// audio from its ALSA card mid-session.
pub(crate) fn merge_held(
    mut present: Vec<DiscoveredDevice>,
    held: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    for device in held {
        match present.iter_mut().find(|p| p.id == device.id) {
            Some(fresh) => carry_physical_identity(fresh, device),
            None => present.push(device.clone()),
        }
    }
    present
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::graph::{Framerate, Resolution};

    fn uvc_h264() -> InputKind {
        InputKind::UvcH264 {
            index: Some("2ca3:0023".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: false,
        }
    }

    #[test]
    fn libuvc_driven_kinds_release_the_v4l2_node() {
        assert!(releases_v4l2_node(&uvc_h264()));
        assert!(releases_v4l2_node(&InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        }));
    }

    #[test]
    fn v4l2_driven_kinds_keep_their_node() {
        assert!(!releases_v4l2_node(&InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        }));
        assert!(!releases_v4l2_node(&InputKind::Mjpeg {
            device: Some("/dev/video1".to_string()),
            resolution: None,
            framerate: None,
        }));
        assert!(!releases_v4l2_node(&InputKind::Camlink {
            device: Some("/dev/video2".to_string()),
        }));
        assert!(!releases_v4l2_node(&InputKind::TestPattern {
            resolution: Resolution::P1080,
            framerate: Framerate::F30,
        }));
    }

    #[test]
    fn a_held_device_missing_from_the_registry_is_added_back() {
        let held = DiscoveredDevice::video("DJIPocket3", "/dev/video1");
        let merged = merge_held(
            vec![DiscoveredDevice::video("HDMI", "/dev/video0")],
            &[held],
        );
        let ids: Vec<&str> = merged.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["/dev/video0", "/dev/video1"]);
    }

    #[test]
    fn a_held_device_still_in_the_registry_is_not_duplicated() {
        let present = vec![
            DiscoveredDevice::video("HDMI", "/dev/video0"),
            DiscoveredDevice::video("DJIPocket3", "/dev/video1"),
        ];
        let merged = merge_held(
            present,
            &[DiscoveredDevice::video("DJIPocket3", "/dev/video1")],
        );
        assert_eq!(merged.len(), 2);
    }

    /// The registry record wins a collision because it is FRESHER — but fresher is
    /// not more complete. A re-enumeration that lands while libuvc still has the
    /// camera's `uvcvideo` driver detached carries no physical group at all, and
    /// letting that win erases the group of the very device the engine is streaming
    /// from — which unbinds Auto audio from the camera's own ALSA card mid-session.
    #[test]
    fn a_group_less_registry_record_never_erases_the_held_devices_group() {
        let held =
            DiscoveredDevice::video("DJIPocket3", "/dev/video1").with_physical_group_id("usb:5-1");
        let merged = merge_held(
            vec![DiscoveredDevice::video("DJIPocket3", "/dev/video1")],
            &[held],
        );

        assert_eq!(merged.len(), 1, "still one row, not a duplicate");
        assert_eq!(merged[0].physical_group_id.as_deref(), Some("usb:5-1"));
    }

    #[test]
    fn holding_nothing_leaves_the_registry_untouched() {
        let present = vec![DiscoveredDevice::video("HDMI", "/dev/video0")];
        assert_eq!(merge_held(present.clone(), &[]), present);
    }
}
