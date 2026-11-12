use cerastream_ipc::constants::ROUTE_REASONS;
use cerastream_ipc::events::ActiveEncode;
use cerastream_ipc::messages::{GetCapabilitiesResult, VideoCodec};
use serde_json::json;

fn capabilities() -> serde_json::Value {
    json!({
        "platform": {
            "supports_h265": false,
            "hardware_accelerated": false,
            "max_resolution": "1920x1080"
        },
        "encoder": {
            "codecs": ["h264"],
            "bitrate_range": {"min": 300, "max": 6000, "unit": "kbps"}
        },
        "sources": []
    })
}

#[test]
fn every_ipc_video_codec_variant_has_its_exact_wire_token() {
    for (codec, token) in [
        (VideoCodec::H264, "h264"),
        (VideoCodec::H265, "h265"),
        (VideoCodec::Av1, "av1"),
    ] {
        assert_eq!(serde_json::to_value(codec).unwrap(), token);
        assert_eq!(
            serde_json::from_value::<VideoCodec>(json!(token)).unwrap(),
            codec
        );
    }
}

#[test]
fn default_codec_is_additive_and_legacy_bytes_stay_unchanged() {
    let legacy = capabilities();
    let decoded: GetCapabilitiesResult = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);

    let mut current = legacy;
    current["encoder"]["default_codec"] = json!("h264");
    let decoded: GetCapabilitiesResult = serde_json::from_value(current.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), current);
}

#[test]
fn default_codec_rejects_a_number_with_a_typed_decode_error() {
    let mut invalid = capabilities();
    invalid["encoder"]["default_codec"] = json!(5);
    let error = serde_json::from_value::<GetCapabilitiesResult>(invalid).unwrap_err();
    assert!(error.is_data(), "{error}");
    assert!(error.to_string().contains("expected a string"), "{error}");
}

#[test]
fn route_reason_preserves_open_tokens_and_legacy_bytes() {
    let legacy = json!({"codec": "h264", "resolution": "1920x1080", "framerate": 30.0});
    let decoded: ActiveEncode = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);

    for reason in ROUTE_REASONS.into_iter().chain(["future-route"]) {
        let mut current = legacy.clone();
        current["route_reason"] = json!(reason);
        let decoded: ActiveEncode = serde_json::from_value(current.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), current, "{reason}");
    }
}
