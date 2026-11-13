use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::dispatch::{handle_method, DispatchError, HandshakeConfig};
use serde_json::{json, Value};

use super::Engine;

fn start() -> Value {
    json!({
        "pipeline": "unknown-pipeline",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "fixed"}
    })
}

async fn refusal(method: &str, params: Value, token: &str) {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let error = handle_method(
        &engine,
        &HandshakeConfig::default(),
        true,
        method,
        Some(params),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, DispatchError::Application { .. }),
        "{error:?}"
    );
    let wire = serde_json::to_value(error.into_response(None)).unwrap();
    assert_eq!(wire["error"]["code"], -32602);
    assert_eq!(wire["error"]["data"]["code"], "cerastream.params.invalid");
    let message = wire["error"]["message"].as_str().unwrap();
    if token == "expected f64" {
        assert_eq!(message, "invalid type: string \"loud\", expected f64");
    } else {
        assert!(
            message.starts_with(&format!("invalid params: {token}:")),
            "{wire}"
        );
    }
    assert_eq!(
        engine.inner.lock().state,
        cerastream_ipc::messages::StreamState::Idle
    );
    assert!(engine.inner.lock().session.is_none());
}

#[tokio::test]
async fn audio_mix_start_returns_typed_unsupported_even_for_empty_inputs() {
    for (inputs, token) in [
        (json!([]), "audio-mix-empty"),
        (
            json!([{"input_id": "embedded", "tracks": [1]}]),
            "audio-mix-embedded-without-network-source",
        ),
    ] {
        let mut params = start();
        params["audio"] = json!({"inputs": inputs});
        refusal("start", params, token).await;
    }
}

#[tokio::test]
async fn audio_mix_update_returns_typed_inactive() {
    refusal(
        "set-audio-mix",
        json!({"inputs": [{"input_id": "embedded", "gain_db": -12.5}]}),
        "audio-mix-inactive",
    )
    .await;
}

#[tokio::test]
async fn audio_mix_loud_gain_returns_typed_params_decode_error() {
    refusal(
        "set-audio-mix",
        json!({"inputs": [{"input_id": "embedded", "gain_db": "loud"}]}),
        "expected f64",
    )
    .await;
}

#[tokio::test]
async fn composition_custom_returns_typed_rect_range() {
    let mut params = start();
    params["composition"] = json!({
        "secondary_input_id": "camera-b", "layout": "custom",
        "rect": {"x": 0.25, "y": 0.125, "width": 0.05, "height": 0.5}
    });
    refusal("start", params, "composition-rect-range").await;
}
