//! `list-devices` wire types — the capture-device row, its capability ladder, and
//! the per-device MODE contract (Todo 18).
//!
//! A capture device is not necessarily one format family. The DJI Osmo Pocket 3
//! (`2ca3:0023`) exposes H.264 **and** MJPEG on the SAME `/dev/video1` node —
//! selecting between them is a `VIDIOC_S_FMT` pixelformat choice, not a different
//! node. The scalar [`CaptureDevice::kind`] can only name ONE family, so before
//! this contract a dual-format camera was classified `uvc_h264` by precedence and
//! its MJPEG ladder was unreachable: the operator could see the modes but never
//! start one.
//!
//! [`CaptureMode`] fixes that WITHOUT breaking anyone. `kind` keeps its exact
//! meaning (the highest-precedence family, byte-identical for every existing
//! consumer) and the additive [`CaptureDevice::modes`] enumerates every usable
//! family the device exposes, each carrying its OWN caps ladder — because the
//! ladders genuinely differ. On the Osmo, H.264 offers 4K at 60/50/48 fps while
//! MJPEG tops out at 30; collapsing them into one list would advertise 4K60 MJPEG,
//! which the device cannot deliver.
//!
//! Two rules the projection must never break:
//!
//!   * **A mode is only listed if it is startable.** A node advertising zero
//!     formats (the Osmo's `/dev/video2`, a metadata node) contributes NO mode.
//!   * **`caps` stays the flat union.** It is the legacy field; a consumer that
//!     never learned about `modes` sees exactly what it saw before.
//!
//! These types live in their own module (rather than `messages.rs`) purely to
//! respect the pure-LOC ceiling registered for `messages.rs`; they are re-exported
//! from [`crate::messages`] so the stable path callers already use still resolves.

use serde::{Deserialize, Serialize};

use crate::device_class::{CaptureDeviceKind, DeviceTransport};
use crate::messages::MediaClass;

/// A capture-format capability (`captureCapSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureCap {
    /// Capture width in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Capture height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// e.g. `"30/1"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<String>,
    /// GStreamer media type the format carries, e.g. `"video/x-h265"`.
    /// Additive (v1); absent on legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

/// One startable capture MODE family of a device (`captureModeSchema`), additive
/// (0.11.0).
///
/// The unit of selection: `pipeline_kind` is exactly what a caller echoes back as
/// `start.input_mode` / `change-config.input_mode` to drive the device in this
/// family. `caps` is the ladder for THIS family alone, never the device-wide
/// union — see the module docs for why merging them would advertise unreachable
/// modes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureMode {
    /// GStreamer media type this mode delivers, e.g. `"image/jpeg"`.
    pub media_type: String,
    /// The capture family driving this mode — and the value `start.input_mode`
    /// takes to select it.
    pub pipeline_kind: CaptureDeviceKind,
    /// The `{width × height × framerate}` ladder for THIS media type only.
    pub caps: Vec<CaptureCap>,
}

/// A capture device (`captureDeviceSchema`) — `list-devices` + `device` events.
/// Every `Option` field is ADDITIVE (absent on a legacy producer, and whenever
/// the engine has nothing true to report); `docs/adr/schema.md` is the contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureDevice {
    /// Stable id used by `switch-input`.
    pub input_id: String,
    /// e.g. `/dev/video0` (the de-dup key).
    pub device_path: String,
    /// Human-readable device label.
    pub display_name: String,
    /// Whether this is a video or audio device.
    pub media_class: MediaClass,
    /// Supported capture formats, when probed. The FLAT union across every media
    /// type — unchanged for legacy consumers. Per-family ladders live in
    /// [`Self::modes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<Vec<CaptureCap>>,
    /// The engine's typed device family (CeraUI falls back to a name/bus heuristic).
    /// A dual-format device reports its HIGHEST-PRECEDENCE family here; the full
    /// set is [`Self::modes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CaptureDeviceKind>,
    /// Additive (0.11.0): every startable mode family this device exposes, each
    /// with its own caps ladder. Absent on a legacy producer, on a device with no
    /// probed caps, and on audio devices. When present it ALWAYS contains the
    /// family named by [`Self::kind`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<CaptureMode>>,
    /// ALSA card id — `media_class: audio` ONLY; distinct from `display_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alsa_card_id: Option<String>,
    /// The real product name, de-duplicated with a `#N` suffix when another device
    /// shares it (`sources::naming`). Absent ⇒ the consumer keeps `display_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// How the device is physically attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<DeviceTransport>,
    /// A reboot-stable hardware identity (`vendor:product` + serial, or the physical
    /// USB port), NOT the reorder-fragile path. A saved selection binds to THIS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_id: Option<String>,
    /// Which single PHYSICAL device this row belongs to (ADR-0008) — a camera and
    /// its own audio interface share it. Absent ⇒ non-USB, and NEVER a match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_group_id: Option<String>,
    /// The USB serial, DIAGNOSTIC ONLY (ADR-0008) — vendors ship placeholder
    /// serials, so no consumer may match, group or select on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_serial: Option<String>,
    /// Additive: the device address the node's provider advertises, carried
    /// verbatim. The engine attaches no meaning to it — the consumer that owns
    /// the address space is the one that matches on it. Absent unless a provider
    /// published one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_address: Option<String>,
}

/// `list-devices` params (`listDevicesParamsSchema`, optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ListDevicesParams {
    /// Filter to a single media class; absent ⇒ all devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_class: Option<MediaClass>,
}

/// `list-devices` result (`listDevicesResultSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListDevicesResult {
    /// The discovered capture devices.
    pub devices: Vec<CaptureDevice>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(width: u32, height: u32, framerate: &str, media_type: &str) -> CaptureCap {
        CaptureCap {
            width: Some(width),
            height: Some(height),
            framerate: Some(framerate.to_string()),
            media_type: Some(media_type.to_string()),
        }
    }

    fn bare_device() -> CaptureDevice {
        CaptureDevice {
            input_id: "/dev/video1".to_string(),
            device_path: "/dev/video1".to_string(),
            display_name: "DJIPocket3".to_string(),
            media_class: MediaClass::Video,
            caps: None,
            kind: None,
            modes: None,
            alsa_card_id: None,
            product_name: None,
            transport: None,
            stable_id: None,
            physical_group_id: None,
            hardware_serial: None,
            device_address: None,
        }
    }

    /// The additive guarantee: a device that reports no modes serializes to the
    /// EXACT legacy bytes — `modes` must never appear as an explicit `null`, or
    /// every 0.10.0 consumer sees a key it has no schema for.
    #[test]
    fn absent_modes_stay_off_the_wire() {
        let json = serde_json::to_string(&bare_device()).unwrap();
        assert!(
            !json.contains("modes"),
            "an absent modes list must not be serialized at all: {json}"
        );
    }

    /// A 0.10.0 producer's bytes still decode — the field is optional on the way in.
    #[test]
    fn legacy_bytes_without_modes_still_decode() {
        let legacy = r#"{
            "input_id": "/dev/video1",
            "device_path": "/dev/video1",
            "display_name": "DJIPocket3",
            "media_class": "video",
            "kind": "uvc_h264"
        }"#;
        let decoded: CaptureDevice = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.kind, Some(CaptureDeviceKind::UvcH264));
        assert_eq!(decoded.modes, None, "legacy bytes carry no modes");
    }

    /// The Osmo shape, and the reason per-mode ladders exist at all: H.264 reaches
    /// 4K60 and MJPEG does not. A single merged ladder would advertise 4K60 MJPEG.
    #[test]
    fn each_mode_carries_its_own_ladder_not_the_union() {
        let device = CaptureDevice {
            kind: Some(CaptureDeviceKind::UvcH264),
            modes: Some(vec![
                CaptureMode {
                    media_type: "video/x-h264".to_string(),
                    pipeline_kind: CaptureDeviceKind::UvcH264,
                    caps: vec![
                        cap(3840, 2160, "60/1", "video/x-h264"),
                        cap(1920, 1080, "30/1", "video/x-h264"),
                    ],
                },
                CaptureMode {
                    media_type: "image/jpeg".to_string(),
                    pipeline_kind: CaptureDeviceKind::Mjpeg,
                    caps: vec![
                        cap(3840, 2160, "30/1", "image/jpeg"),
                        cap(1920, 1080, "30/1", "image/jpeg"),
                    ],
                },
            ]),
            ..bare_device()
        };

        let modes = device.modes.as_ref().unwrap();
        let h264 = &modes[0];
        let mjpeg = &modes[1];

        assert!(
            h264.caps
                .iter()
                .any(|c| c.framerate.as_deref() == Some("60/1")),
            "H.264 keeps its 4K60 rung"
        );
        assert!(
            !mjpeg
                .caps
                .iter()
                .any(|c| c.framerate.as_deref() == Some("60/1")),
            "MJPEG must NOT inherit H.264's 60 fps rung — the device cannot deliver it"
        );
        assert_eq!(
            device.kind,
            Some(modes[0].pipeline_kind),
            "the scalar kind is the highest-precedence mode"
        );
    }

    #[test]
    fn a_mode_round_trips_on_the_wire() {
        let mode = CaptureMode {
            media_type: "image/jpeg".to_string(),
            pipeline_kind: CaptureDeviceKind::Mjpeg,
            caps: vec![cap(1920, 1080, "30/1", "image/jpeg")],
        };
        let json = serde_json::to_string(&mode).unwrap();
        assert!(json.contains(r#""pipeline_kind":"mjpeg""#), "{json}");
        assert_eq!(serde_json::from_str::<CaptureMode>(&json).unwrap(), mode);
    }
}
