use cerastream_core::graph::Overrides;
use cerastream_core::sources::{CapsSummary, DiscoveredDevice, InputKind, PlatformHints};
use cerastream_ipc::messages::CaptureDeviceKind;

use super::super::capture::{
    capture_input_codec_token, capture_intent_from_pipeline, network_leg, requested_capture_mode,
    resolve_input_kind_in_mode, CaptureIntent,
};
use super::*;

fn camera(id: &str, media_types: &[&str]) -> DiscoveredDevice {
    let mut device = DiscoveredDevice::video(id, id);
    device.caps_summary = CapsSummary {
        media_types: media_types
            .iter()
            .map(|media| (*media).to_string())
            .collect(),
        ..Default::default()
    };
    device
}

fn mjpeg_on_a() -> StartParams {
    StartParams {
        pipeline: "usb_mjpeg".into(),
        input_id: Some("camera-a".into()),
        input_mode: Some(CaptureDeviceKind::Mjpeg),
        ..start_params()
    }
}

fn resolve(params: &StartParams, device: &DiscoveredDevice) -> Result<InputKind, EngineError> {
    resolve_input_kind_in_mode(
        capture_intent_from_pipeline(&params.pipeline)?,
        device,
        &Overrides::default(),
        super::super::hardware::resolve_video_codec(
            params.codec,
            super::super::hardware::platform_profile(HardwareKind::Rk3588),
        )?,
        requested_capture_mode(params.input_mode)?,
    )
}

#[test]
fn wire_mode_clear_uses_destination_defaults_without_pinning_a_family() {
    for (pipeline, media_types, expected) in [
        ("libuvch264", &["video/x-h264", "image/jpeg"][..], "h264"),
        ("libuvch264", &["video/x-h264"][..], "h264"),
        ("usb_mjpeg", &["image/jpeg"][..], "mjpeg"),
    ] {
        let delta: ChangeConfigParams = serde_json::from_value(serde_json::json!({
            "pipeline":pipeline, "input_id":"camera-b", "input_mode":null
        }))
        .unwrap();
        let merged = merge_delta(&mjpeg_on_a(), &delta);

        assert_eq!(merged.input_mode, None, "{media_types:?}");
        assert_eq!(merged.input_id.as_deref(), Some("camera-b"));
        assert_eq!(
            capture_input_codec_token(&resolve(&merged, &camera("camera-b", media_types)).unwrap())
                .as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn cleared_mode_keeps_codec_matching_for_later_output_changes() {
    let device = camera("camera-b", &["video/x-h265", "video/x-h264", "image/jpeg"]);
    let clear: ChangeConfigParams = serde_json::from_str(
        r#"{"pipeline":"libuvch264","input_id":"camera-b","input_mode":null,"codec":"h264"}"#,
    )
    .unwrap();
    let automatic = merge_delta(&mjpeg_on_a(), &clear);
    assert!(matches!(
        resolve(&automatic, &device).unwrap(),
        InputKind::UvcH264 { .. }
    ));

    let codec_only: ChangeConfigParams = serde_json::from_str(r#"{"codec":"h265"}"#).unwrap();
    let recoded = merge_delta(&automatic, &codec_only);
    assert_eq!(recoded.input_mode, None);
    assert!(matches!(
        resolve(&recoded, &device).unwrap(),
        InputKind::UvcH265 { .. }
    ));
}

#[test]
fn mode_clear_reaches_raw_hdmi_and_camlink_defaults() {
    for pipeline in ["hdmi", "camlink"] {
        let mut device = camera("camera-b", &["video/x-raw"]);
        device.platform_hints = PlatformHints {
            driver: (pipeline == "hdmi").then(|| "rk_hdmirx".into()),
            vendor_id: (pipeline == "camlink").then(|| "0fd9".into()),
            product_id: (pipeline == "camlink").then(|| "0066".into()),
            ..Default::default()
        };
        if pipeline == "camlink" {
            device.display_name = "Cam Link 4K".into();
        }
        let delta: ChangeConfigParams = serde_json::from_value(serde_json::json!({
            "pipeline":pipeline, "input_id":"camera-b", "input_mode":null
        }))
        .unwrap();
        let merged = merge_delta(&mjpeg_on_a(), &delta);
        let kind = resolve(&merged, &device).unwrap();

        match pipeline {
            "hdmi" => assert!(matches!(kind, InputKind::HdmiV4l2 { .. })),
            "camlink" => assert!(matches!(kind, InputKind::Camlink { .. })),
            _ => unreachable!(),
        }
        assert_eq!(merged.input_mode, None);
    }
}

#[test]
fn non_capture_clear_removes_both_selectors_before_returning_to_capture() {
    for pipeline in ["test", "rtmp", "srt"] {
        let delta: ChangeConfigParams = serde_json::from_value(serde_json::json!({
            "pipeline":pipeline, "input_id":null, "input_mode":null
        }))
        .unwrap();
        let merged = merge_delta(&mjpeg_on_a(), &delta);

        assert_eq!(merged.input_id, None, "{pipeline}");
        assert_eq!(requested_capture_mode(merged.input_mode).unwrap(), None);
        let intent = capture_intent_from_pipeline(&merged.pipeline).unwrap();
        assert!(matches!(intent, CaptureIntent::TestPattern) || network_leg(intent).is_some());
        let back: ChangeConfigParams =
            serde_json::from_str(r#"{"pipeline":"libuvch264","input_id":"camera-b"}"#).unwrap();
        assert!(matches!(
            resolve(
                &merge_delta(&merged, &back),
                &camera("camera-b", &["video/x-h264"])
            )
            .unwrap(),
            InputKind::UvcH264 { .. }
        ));
    }
}

#[test]
fn omission_retains_and_concrete_modes_replace_with_unsupported_refusal() {
    let base = mjpeg_on_a();
    let omitted: ChangeConfigParams =
        serde_json::from_str(r#"{"pipeline":"libuvch264","input_id":"camera-b"}"#).unwrap();
    let retained = merge_delta(&base, &omitted);
    let dual = camera("camera-b", &["video/x-h264", "image/jpeg"]);
    assert!(matches!(
        resolve(&retained, &dual).unwrap(),
        InputKind::Mjpeg { .. }
    ));
    assert_eq!(retained.input_mode, base.input_mode);

    let concrete: ChangeConfigParams = serde_json::from_str(
        r#"{"pipeline":"libuvch264","input_id":"camera-b","input_mode":"uvc_h264"}"#,
    )
    .unwrap();
    let replaced = merge_delta(&base, &concrete);
    assert!(matches!(
        resolve(&replaced, &dual).unwrap(),
        InputKind::UvcH264 { .. }
    ));
    assert_eq!(replaced.input_mode, Some(CaptureDeviceKind::UvcH264));

    let unsupported: ChangeConfigParams =
        serde_json::from_str(r#"{"input_id":"camera-b","input_mode":"mjpeg"}"#).unwrap();
    let error = resolve(
        &merge_delta(&base, &unsupported),
        &camera("camera-b", &["video/x-h264"]),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        EngineError::ParamsInvalid(ref reason)
            if reason.starts_with("input-format-unsupported:") && reason.contains("image/jpeg")
    ));
    let unrelated: ChangeConfigParams = serde_json::from_str(r#"{"framerate":60}"#).unwrap();
    let merged = merge_delta(&base, &unrelated);
    assert_eq!(merged.input_id, base.input_id);
    assert_eq!(merged.input_mode, base.input_mode);
}
