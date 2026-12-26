use super::*;
use cerastream_ipc::{handle_method, Dispatch, HandshakeConfig};
use gstreamer::prelude::*;
use serde_json::{json, Value};

fn engine() -> Engine {
    gst::init().expect("GStreamer");
    Engine::new(Config::default(), HardwareKind::Generic)
}

fn params(pipeline: &str) -> StartParams {
    serde_json::from_value(json!({
        "pipeline": pipeline,
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive"},
        "video_passthrough": "off", "audio": {"mode": "none"}
    }))
    .expect("start params")
}

async fn roster(engine: &Engine) -> Value {
    match handle_method(
        engine,
        &HandshakeConfig::default(),
        true,
        "list-switch-targets",
        None,
    )
    .await
    .expect("session query must be implemented")
    {
        Dispatch::Reply(value) => value,
        other => panic!("expected reply, got {other:?}"),
    }
}

#[tokio::test]
async fn idle_catalog_does_not_offer_session_switch_targets() {
    // Given an idle engine which can build test sources.
    let engine = engine();
    assert!(engine
        .get_capabilities()
        .await
        .unwrap()
        .sources
        .iter()
        .any(|s| s.id == "test"));
    // When asking for current-session targets, not build capabilities.
    let result = roster(&engine).await;
    // Then there is no session and no target.
    assert_eq!(result, json!({"switch_targets": []}));
}

#[tokio::test]
async fn synthetic_session_roster_uses_built_legs_not_capture_discovery() {
    // Given a real synthetic session graph and a registry-only device.
    let engine = engine();
    let session = engine
        .build_session(&params("test"))
        .expect("synthetic graph");
    let session_id = session.session_id.clone();
    engine.inner.lock().session = Some(session);
    {
        let mut registry = engine.device_registry.lock().unwrap();
        registry.observe_added(
            DiscoveredDevice::video("Not built", "unbuilt"),
            Instant::now(),
        );
        registry.flush(Instant::now() + std::time::Duration::from_secs(1));
    }
    // When reading both authoritative surfaces.
    let result = roster(&engine).await;
    let status = serde_json::to_value(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode(),
    )
    .unwrap();
    // Then only the two built legs are switch targets, using the actuator's ids.
    assert_eq!(result["session_id"], session_id);
    assert_eq!(result["active_input"], "a");
    assert_eq!(
        result["switch_targets"],
        json!([
            {"input_id": "a", "kind": "synthetic"},
            {"input_id": "b", "kind": "synthetic"}
        ])
    );
    assert_eq!(status["switch_targets"], result["switch_targets"]);
    engine.shutdown().await;
}

#[tokio::test]
async fn passthrough_has_no_targets_even_when_idle_catalog_offers_test() {
    // Given a graph with no switch, as built by passthrough.
    let engine = engine();
    assert!(engine
        .get_capabilities()
        .await
        .unwrap()
        .sources
        .iter()
        .any(|s| s.id == "test"));
    let mut session = engine.build_session(&params("test")).unwrap();
    session.mode = SessionMode::Passthrough;
    session.switch = None;
    engine.inner.lock().session = Some(session);
    // When querying a passthrough session.
    let result = roster(&engine).await;
    let status = serde_json::to_value(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode(),
    )
    .unwrap();
    // Then even retained leg records cannot advertise an absent actuator.
    assert_eq!(result["switch_targets"], json!([]));
    assert_eq!(status["switch_targets"], json!([]));
    engine.shutdown().await;
}

#[tokio::test]
async fn composition_has_no_program_switch_targets() {
    // Given composition's no-switch topology (no hardware required).
    let engine = engine();
    let mut session = engine.build_session(&params("test")).unwrap();
    session.mode = SessionMode::Composition;
    session.switch = None;
    engine.inner.lock().session = Some(session);
    // When querying the unrelated program-switch actuator.
    let result = roster(&engine).await;
    // Then composition inputs are not offered as whole-program targets.
    assert_eq!(result["switch_targets"], json!([]));
    engine.shutdown().await;
}

#[tokio::test]
async fn degraded_capture_is_absent_while_discovery_still_lists_it() {
    // Given one playable and one signal-less discovered capture.
    let engine = engine();
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        if id == "lost" {
            return Ok(None);
        }
        super::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    {
        let mut registry = engine.device_registry.lock().unwrap();
        let now = Instant::now();
        for id in ["ready", "lost"] {
            registry.observe_added(DiscoveredDevice::video(id, id), now);
        }
        registry.flush(now + std::time::Duration::from_secs(1));
    }
    let session = engine
        .build_session(&params("auto"))
        .expect("degraded graph");
    engine.inner.lock().session = Some(session);
    // When querying the graph's targets.
    let result = roster(&engine).await;
    // Then presence alone is insufficient; only the playable capture is offered.
    assert_eq!(
        result["switch_targets"],
        json!([
            {"input_id": "ready", "kind": "capture"},
            {"input_id": "a", "kind": "synthetic"},
            {"input_id": "b", "kind": "synthetic"}
        ])
    );
    engine.shutdown().await;
}

#[test]
fn synthetic_session_sets_two_explicit_discriminating_colorimetries() {
    // Given the actual production session builder, without any capture device.
    let engine = engine();
    let mut session = engine.build_session(&params("test")).unwrap();
    // When examining each built leg's terminal capsfilter.
    let colors: Vec<_> = session
        .legs
        .iter()
        .map(|leg| {
            let queue = leg.sink_pad.peer().unwrap().parent_element().unwrap();
            let filter = queue
                .static_pad("sink")
                .unwrap()
                .peer()
                .unwrap()
                .parent_element()
                .unwrap();
            let caps = filter.property::<gst::Caps>("caps");
            (
                leg.id.clone(),
                caps.structure(0).unwrap().get::<String>("colorimetry").ok(),
            )
        })
        .collect();
    session.teardown();
    // Then neither leg can inherit an encoder default, B keeps transfer 7, and
    // the passive standby leg (Todo 7) carries the same bt709 as A.
    assert_eq!(
        colors,
        vec![
            ("a".into(), Some("bt709".into())),
            ("b".into(), Some("2:4:7:1".into())),
            ("standby".into(), Some("bt709".into())),
        ]
    );
}

#[tokio::test]
async fn stale_target_is_removed_and_refused_without_rebuilding_the_session() {
    // Given a built target that disappears after the consumer queries it.
    let engine = engine();
    let session = engine.build_session(&params("test")).unwrap();
    engine.inner.lock().session = Some(session);
    let before = roster(&engine).await;
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let pad = session.leg_pad("b").unwrap();
        pad.peer().unwrap().unlink(pad).unwrap();
    }
    // When the stale selection reaches the actual actuator.
    let error = engine
        .switch_input(SwitchInputParams {
            input_id: "b".into(),
            mode: cerastream_ipc::messages::InputMode::Manual,
        })
        .await
        .unwrap_err();
    // Then it is refused, and the fresh roster reflects the same surviving session.
    assert!(matches!(error, EngineError::DeviceNotFound(id) if id == "b"));
    let after = roster(&engine).await;
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(
        after["switch_targets"],
        json!([{"input_id": "a", "kind": "synthetic"}])
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn synthetic_colorimetry_follows_live_switch_to_encoder_sink() {
    // Given the production graph and an encoder-boundary observation per frame.
    let engine = engine();
    let session = engine.build_session(&params("test")).unwrap();
    let pipeline = session.pipeline.clone();
    let encoder = session.encoder.clone().unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel(256);
    encoder
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
            let color = pad
                .current_caps()
                .and_then(|caps| caps.structure(0)?.get::<String>("colorimetry").ok());
            let _ = tx.try_send(color);
            gst::PadProbeReturn::Ok
        });
    engine.inner.lock().session = Some(session);
    pipeline.set_state(gst::State::Playing).unwrap();
    // When switching A→B→A through the engine actuator without graph replacement.
    for (id, expected) in [("a", "bt709"), ("b", "2:4:7:1"), ("a", "bt709")] {
        engine
            .switch_input(SwitchInputParams {
                input_id: id.into(),
                mode: cerastream_ipc::messages::InputMode::Manual,
            })
            .await
            .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut matching = 0;
        while matching < 5 {
            let color = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("frames reach encoder");
            if color.as_deref() == Some(expected) {
                matching += 1;
            }
        }
    }
    // Then all three intervals delivered explicitly tagged frames to the same encoder.
    assert_eq!(pipeline.current_state(), gst::State::Playing);
    assert_eq!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .encoder
            .as_ref(),
        Some(&encoder)
    );
    engine.shutdown().await;
}
