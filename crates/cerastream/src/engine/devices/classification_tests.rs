//! Field-regression fixtures: identity is independent of raw pixel format.

use super::*;
use crate::engine::capture::{resolve_input_kind, CaptureIntent};
use cerastream_core::graph::{Overrides, SourceKind, VideoCodec};
use cerastream_core::sources::{InputKind, PlatformHints};

fn raw_camera(name: &str, vendor: &str, product: &str) -> DiscoveredDevice {
    DiscoveredDevice::video(name, "/dev/video9")
        .with_hints(PlatformHints {
            driver: Some("uvcvideo".into()),
            vendor_id: Some(vendor.into()),
            product_id: Some(product.into()),
            ..Default::default()
        })
        // GREY/GRAY8 is projected by discovery as video/x-raw; pixel format is
        // not retained in CapsEntry. This is the exact IR node's wire ladder.
        .with_caps_entries(vec![CapsEntry::new("video/x-raw")
            .dims(340, 340)
            .framerate("30/1")])
}

#[test]
fn brio_monochrome_node_is_raw_video_not_camlink() {
    // Given the built-in IR node, with the BRIO's non-Elgato USB identity.
    let device = raw_camera("Logitech BRIO", "046d", "085e");
    gstreamer::init().expect("GStreamer initializes");
    let grey = gstreamer::Caps::builder("video/x-raw")
        .field("format", "GRAY8")
        .field("width", 340i32)
        .field("height", 340i32)
        .field("framerate", gstreamer::Fraction::new(30, 1))
        .build();
    assert_eq!(
        device.caps_summary,
        cerastream_core::sources::summarize_caps(&grey)
    );
    // When projected through the production list-devices mapper.
    let devices = map_devices_with(&[device], |_| DvProbe::Unsupported, no_deliverable_verdict);
    let wire = serde_json::to_value(&devices[0]).expect("wire serialization");
    // Then its identity and fixed mode remain, without a streamable mode claim.
    assert_eq!(wire["kind"], "raw_video");
    assert_eq!(wire["caps"][0]["width"], 340);
    assert_eq!(wire["caps"][0]["height"], 340);
    assert_eq!(wire["caps"][0]["framerate"], "30/1");
    assert!(devices[0].modes.is_none());
}

#[test]
fn generic_raw_camera_cannot_open_the_camlink_path() {
    let device = raw_camera("Monochrome camera", "1234", "5678");
    for intent in [
        CaptureIntent::Auto,
        CaptureIntent::Explicit(SourceKind::Camlink),
    ] {
        let result = resolve_input_kind(intent, &device, &Overrides::default(), VideoCodec::H264);
        assert!(
            matches!(result, Err(EngineError::ParamsInvalid(_))),
            "{result:?}"
        );
    }
}

#[test]
fn identified_camlink_keeps_its_wire_kind_and_capture_path() {
    let device = raw_camera("Cam Link 4K", "0x0FD9", "0X0066");
    let kind = device_capture_kind(&device);
    assert_eq!(kind, CaptureDeviceKind::Camlink);
    let resolved = resolve_input_kind(
        CaptureIntent::Auto,
        &device,
        &Overrides::default(),
        VideoCodec::H264,
    );
    assert!(matches!(resolved, Ok(InputKind::Camlink { .. })));
}

#[test]
fn camlink_name_cannot_override_a_different_usb_identity() {
    let device = raw_camera("Cam Link 4K", "1234", "0066");
    assert_eq!(device_capture_kind(&device).as_str(), "raw_video");
}

#[test]
fn capless_metadata_node_is_unknown_not_a_camlink() {
    let device = raw_camera("Logitech BRIO", "046d", "085e").with_caps_entries(vec![]);
    assert_eq!(device_capture_kind(&device).as_str(), "unknown");
}

#[test]
fn camlink_requires_both_usb_fields_and_the_secondary_card_identity() {
    for (name, vendor, product) in [
        ("Cam Link 4K", "", "0066"),
        ("Cam Link 4K", "0fd9", ""),
        ("Cam Link 4K", "0fd9", "9999"),
        ("Other camera", "0fd9", "0066"),
    ] {
        assert_eq!(
            device_capture_kind(&raw_camera(name, vendor, product)).as_str(),
            "raw_video"
        );
    }
}

#[test]
fn brio_colour_node_keeps_mjpeg_precedence() {
    let device = raw_camera("Logitech BRIO", "046d", "085e").with_caps_entries(vec![
        CapsEntry::new("video/x-raw")
            .dims(3840, 2160)
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("60/1"),
    ]);
    assert_eq!(device_capture_kind(&device), CaptureDeviceKind::Mjpeg);
    assert!(matches!(
        resolve_input_kind(
            CaptureIntent::Auto,
            &device,
            &Overrides::default(),
            VideoCodec::H264
        ),
        Ok(InputKind::Mjpeg { .. })
    ));
}

#[test]
fn hdmirx_driver_identity_survives_raw_and_signal_absent_caps() {
    for driver in ["rk_hdmirx", "snps_hdmirx", "rockchip-hdmi_rx"] {
        for entries in [vec![], vec![CapsEntry::new("video/x-raw")]] {
            let device = DiscoveredDevice::video("HDMI", "/dev/hdmirx")
                .with_hints(PlatformHints {
                    driver: Some(driver.into()),
                    ..Default::default()
                })
                .with_caps_entries(entries);
            assert_eq!(device_capture_kind(&device), CaptureDeviceKind::Hdmi);
        }
    }
}
