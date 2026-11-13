//! Literal witnesses for the additive audio/geometry wire contract.
use cerastream_ipc::constants::{
    AUDIO_GAIN_DB_MAX, AUDIO_GAIN_DB_MIN, AUDIO_MIX_FEATURE, AUDIO_MIX_MAX_INPUTS,
    AUDIO_MIX_MAX_TRACKS, COMPOSITION_GEOMETRY_FEATURE, COMPOSITION_RECT_MIN, ENGINE_FEATURES,
};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    AudioConfig, AudioInputConfig, AudioMixUpdate, CompositionConfig, CompositionLayout,
    GetCapabilitiesResult, SetAudioMixParams, SetAudioMixResult,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

fn round_trip<T: DeserializeOwned + Serialize>(wire: Value) {
    let decoded: T = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
}

fn capabilities() -> Value {
    json!({
        "platform": {"supports_h265": false, "hardware_accelerated": false,
                     "max_resolution": "1920x1080"},
        "encoder": {"codecs": ["h264"],
                    "bitrate_range": {"min": 300, "max": 6000, "unit": "kbps"}},
        "sources": []
    })
}

#[test]
fn audio_inputs_preserve_ids_tracks_decibels_mute_and_millisecond_delay() {
    round_trip::<AudioConfig>(json!({"inputs": [
        {"input_id": "embedded", "tracks": [1, 2, 3, 4],
         "gain_db": -12.5, "mute": true, "delay_ms": 321},
        {"input_id": "usb:microphone", "tracks": [1]}
    ]}));
}

#[test]
fn new_optional_fields_omit_unset_values_and_decode_legacy_payloads() {
    round_trip::<AudioConfig>(json!({}));
    round_trip::<CompositionConfig>(json!({
        "secondary_input_id": "camera-b", "layout": "pip-top-right"
    }));
    round_trip::<GetCapabilitiesResult>(capabilities());
    round_trip::<Event>(json!({"type": "audio-level", "seq": 3}));
    let empty: Event = serde_json::from_value(json!({
        "type": "audio-level", "seq": 3, "inputs": []
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(empty).unwrap(),
        json!({
            "type": "audio-level", "seq": 3
        })
    );
}

#[test]
fn custom_rectangle_round_trips_output_frame_fractions() {
    round_trip::<CompositionConfig>(json!({
        "secondary_input_id": "camera-b", "layout": "custom", "alpha": 0.65,
        "rect": {"x": 0.333, "y": 0.125, "width": 0.5, "height": 0.25}
    }));
}

#[test]
fn audio_mix_capabilities_preserve_counts_decibels_and_milliseconds() {
    let mut wire = capabilities();
    wire["audio_mix"] = json!({
        "max_inputs": 4, "max_tracks": 4,
        "gain_db_min": -60.0, "gain_db_max": 12.0, "delay_ms_max": 2000
    });
    round_trip::<GetCapabilitiesResult>(wire);
}

#[test]
fn per_input_levels_round_trip_channels_and_dbfs_arrays() {
    round_trip::<Event>(json!({
        "type": "audio-level", "seq": 4,
        "inputs": [{"input_id": "embedded", "channels": 2,
                    "rms_db": [-12.5, -18.0], "peak_db": [-3.0, -6.0]}]
    }));
}

#[test]
fn set_audio_mix_round_trips_partial_updates_and_full_applied_state() {
    round_trip::<SetAudioMixParams>(json!({"inputs": [
        {"input_id": "embedded", "gain_db": -12.5, "mute": false, "delay_ms": 250},
        {"input_id": "usb:microphone"}
    ]}));
    round_trip::<SetAudioMixResult>(json!({"inputs": [
        {"input_id": "embedded", "gain_db": -12.5, "mute": false, "delay_ms": 250}
    ]}));
    let input: AudioInputConfig = serde_json::from_value(json!({
        "input_id": "embedded", "tracks": [1]
    }))
    .unwrap();
    assert_eq!(input.gain_db, None);
    assert_eq!(input.mute, None);
    assert_eq!(input.delay_ms, None);
    let update: AudioMixUpdate = serde_json::from_value(json!({"input_id": "embedded"})).unwrap();
    assert_eq!(update.gain_db, None);
    assert_eq!(update.mute, None);
    assert_eq!(update.delay_ms, None);
}

#[test]
fn audio_geometry_limits_and_reserved_feature_tokens_are_literal_and_unadvertised() {
    assert_eq!(AUDIO_MIX_MAX_INPUTS, 4);
    assert_eq!(AUDIO_MIX_MAX_TRACKS, 4);
    assert_eq!(AUDIO_GAIN_DB_MIN, -60.0);
    assert_eq!(AUDIO_GAIN_DB_MAX, 12.0);
    assert_eq!(COMPOSITION_RECT_MIN, 0.125);
    assert_eq!(AUDIO_MIX_FEATURE, "audio-mix");
    assert_eq!(COMPOSITION_GEOMETRY_FEATURE, "composition-geometry");
    assert!(!ENGINE_FEATURES.contains(&"audio-mix"));
    assert!(!ENGINE_FEATURES.contains(&"composition-geometry"));
}

#[test]
fn every_composition_layout_keeps_its_literal_serde_and_property_nick() {
    for (layout, nick) in [
        (CompositionLayout::PipTopRight, "pip-top-right"),
        (CompositionLayout::PipTopLeft, "pip-top-left"),
        (CompositionLayout::PipBottomRight, "pip-bottom-right"),
        (CompositionLayout::PipBottomLeft, "pip-bottom-left"),
        (CompositionLayout::PbpLeftRight, "pbp-left-right"),
        (CompositionLayout::PbpTopBottom, "pbp-top-bottom"),
        (CompositionLayout::Custom, "custom"),
    ] {
        assert_eq!(layout.as_str(), nick);
        assert_eq!(serde_json::to_value(layout).unwrap(), nick);
        assert_eq!(
            serde_json::from_value::<CompositionLayout>(json!(nick)).unwrap(),
            layout
        );
    }
}
