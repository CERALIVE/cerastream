//! Device-classification wire enums for `list-devices` / the `device` event.
//!
//! Two independent axes describe a capture device on the wire, both additive and
//! both optional (a legacy producer omits them):
//!
//!   * [`CaptureDeviceKind`] — the engine's resolved capture *family* (HDMI-RX,
//!     UVC H.264/H.265, MJPEG, Cam Link, audio, test, network). CeraUI groups a
//!     device by what the engine says it is rather than by a name heuristic.
//!   * [`DeviceTransport`] — how the device is physically *attached* (USB / HDMI /
//!     Bluetooth / onboard). Rendered as the transport tag beside the product name
//!     (`RØDE NT-USB · USB`).
//!
//! Both are re-exported from [`crate::messages`] so the stable wire-type path
//! `cerastream_ipc::messages::{CaptureDeviceKind, DeviceTransport}` is unchanged.

use serde::{Deserialize, Serialize};

/// Engine-typed capture-device family (`captureDeviceKindSchema`). Additive
/// (0.4.0): the engine's resolved `InputKind` so CeraUI groups a device by what
/// the engine says it is (a UVC/USB dongle is `uvc_h264`/`mjpeg`, never mislabeled
/// HDMI by a name heuristic). Absent on a legacy producer ⇒ CeraUI falls back to
/// its bus-probe / regex heuristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDeviceKind {
    /// HDMI capture (`/dev/hdmirx`, raw).
    Hdmi,
    /// UVC camera delivering hardware-compressed H.264.
    UvcH264,
    /// UVC camera delivering hardware-compressed H.265.
    UvcH265,
    /// USB capture delivering MJPEG.
    Mjpeg,
    /// Elgato Cam Link (raw YUY2).
    Camlink,
    /// Uncompressed video without an identified HDMI-RX or Cam Link capture path.
    /// Additive (0.19.0): presence is not a promise of streamability.
    RawVideo,
    /// A video node with no usable advertised capture format (e.g. metadata).
    /// Additive (0.19.0); never a selectable capture mode.
    Unknown,
    /// An audio capture device.
    Audio,
    /// The `videotestsrc` test-pattern program.
    Test,
    /// A network ingest source (RTMP/SRT re-ingest).
    Network,
}

impl CaptureDeviceKind {
    /// The stable wire token (matches the serde rename), for error messages that
    /// must name the value the CALLER sent rather than a Rust variant name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hdmi => "hdmi",
            Self::UvcH264 => "uvc_h264",
            Self::UvcH265 => "uvc_h265",
            Self::Mjpeg => "mjpeg",
            Self::Camlink => "camlink",
            Self::RawVideo => "raw_video",
            Self::Unknown => "unknown",
            Self::Audio => "audio",
            Self::Test => "test",
            Self::Network => "network",
        }
    }
}

/// How a capture device is physically attached (`deviceTransportSchema`). Additive
/// (Todo 20): the transport tag CeraUI renders beside the product name. Distinct
/// from [`CaptureDeviceKind`] — a USB HDMI-to-USB dongle is `kind: uvc_h264` but
/// `transport: usb`, while the SoC's dedicated HDMI-RX port is `transport: hdmi`.
/// Absent on a legacy producer or when no hint identifies a transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransport {
    /// USB-attached (UVC camera, USB audio gadget, HDMI-to-USB dongle).
    Usb,
    /// The SoC's dedicated HDMI-RX capture port — NOT an HDMI-to-USB dongle.
    Hdmi,
    /// A Bluetooth audio source.
    Bluetooth,
    /// An onboard PCI/SoC codec or virtual source with no removable transport.
    Onboard,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_device_kind_wire_strings() {
        for (kind, wire) in [
            (CaptureDeviceKind::Hdmi, "hdmi"),
            (CaptureDeviceKind::UvcH264, "uvc_h264"),
            (CaptureDeviceKind::UvcH265, "uvc_h265"),
            (CaptureDeviceKind::Mjpeg, "mjpeg"),
            (CaptureDeviceKind::Camlink, "camlink"),
            (CaptureDeviceKind::RawVideo, "raw_video"),
            (CaptureDeviceKind::Unknown, "unknown"),
            (CaptureDeviceKind::Audio, "audio"),
            (CaptureDeviceKind::Test, "test"),
            (CaptureDeviceKind::Network, "network"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<CaptureDeviceKind>(serde_json::json!(wire)).unwrap(),
                kind
            );
            assert_eq!(kind.as_str(), wire);
        }
    }

    #[test]
    fn device_transport_wire_strings() {
        for (transport, wire) in [
            (DeviceTransport::Usb, "usb"),
            (DeviceTransport::Hdmi, "hdmi"),
            (DeviceTransport::Bluetooth, "bluetooth"),
            (DeviceTransport::Onboard, "onboard"),
        ] {
            assert_eq!(serde_json::to_value(transport).unwrap(), wire);
        }
    }
}
