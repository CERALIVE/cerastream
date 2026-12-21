use super::*;

#[tokio::test]
async fn orientation_unavailable_is_not_a_match_failure_on_any_start_path() {
    let (engine, probe, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let camera = DiscoveredDevice::video("wide", "front").with_caps_entries(vec![CapsEntry::new(
        "image/jpeg",
    )
    .dims(1920, 1080)
    .framerate("30/1")]);
    *engine.device_registry_guard() = registry_with(camera);
    for method in ["legacy", "start", "start-verified"] {
        let mut params = serde_json::to_value(race_start_params()).unwrap();
        params["pipeline"] = json!("auto");
        params["input_id"] = json!("front");
        params["input_mode"] = json!("mjpeg");
        params["source_orientation"] = json!("portrait");
        params["picture_shape"] = json!("match-feed");
        if method != "legacy" {
            params["attempt_id"] = peer.prepare().await;
        }
        if method == "start-verified" {
            params["mic_route_proofs"] = json!([]);
        }
        let reply = peer
            .call(if method == "legacy" { "start" } else { method }, params)
            .await;
        assert_eq!(
            reply["error"]["data"]["code"], "cerastream.params.invalid",
            "{reply}"
        );
        assert_eq!(
            reply["error"]["data"]["reason"], "source-orientation-unavailable",
            "{reply}"
        );
        assert!(engine.inner.lock().session.is_none());
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn orientation_is_ignored_by_hdmi_and_network_inputs() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    for pipeline in ["hdmi", "rtmp", "srt"] {
        let mut params = race_start_params();
        params.pipeline = pipeline.into();
        let expected = params.clone();
        params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Portrait);
        engine.prepare_orientation(&mut params).unwrap();
        assert_eq!(params, expected);
    }
}

#[tokio::test]
async fn orientation_delta_never_changes_the_running_session() {
    let (engine, probe, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let params = serde_json::to_value(race_start_params()).unwrap();
    let started = peer.call("start", params).await;
    assert!(started["result"].is_object(), "{started}");
    let snapshot = || {
        let inner = engine.inner.lock();
        (
            inner.session.as_ref().unwrap().pipeline.clone(),
            inner.current_params.clone(),
        )
    };
    let before = snapshot();
    let stopped = probe.stopped.load(Ordering::SeqCst);
    for delta in [
        json!({"source_orientation":"portrait"}),
        json!({"source_orientation":"portrait","resolution":"1280x720"}),
        json!({"source_orientation":null,"framerate":30}),
    ] {
        let reply = peer.call("change-config", delta).await;
        assert_eq!(
            reply["error"]["data"]["code"], "cerastream.params.invalid",
            "{reply}"
        );
        assert_eq!(snapshot(), before);
        assert_eq!(probe.stopped.load(Ordering::SeqCst), stopped);
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn orientation_capability_requires_fit() {
    let (_engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let reply = peer.call("get-capabilities", Value::Null).await;
    assert!(reply["result"]["features"]
        .as_array()
        .unwrap()
        .contains(&json!("source-orientation")));
}
