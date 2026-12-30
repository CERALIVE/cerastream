use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_inset_camera_is_used_when_the_main_camera_returns() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, mut cameras) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    cameras.push(device("side", "serial-C", &[(1280, 720)]));
    *engine.device_registry_guard() = registry_with_devices(cameras[1..].to_vec());
    let inset = json!({"secondary_input_id":"side","layout":"pip-bottom-left"});
    let edit = json!({"composition":inset});
    assert_eq!(change(&engine, edit).await, ConfigChangePhase::Applied);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    assert_eq!(asked_after_a_while(&engine), None);

    cameras[0].id = "front-2".into();
    assert_eq!(plugged_in_again(&engine, cameras).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    assert_eq!(pending.projection.input_id.as_deref(), Some("front-2"));
    assert_eq!(
        pending.projection.composition,
        Some(serde_json::from_value(inset).unwrap())
    );
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_the_inset_does_not_cancel_the_return() {
    if !isolated() {
        return;
    }
    let edit = json!({"composition":{"secondary_input_id":"rear","layout":"pip-bottom-left"}});
    layout_after_change(edit, ConfigChangePhase::Applied).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_switch_swaps_the_waiting_layout() {
    if isolated() {
        a_switch_swaps_the_waiting_layout(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_switch_swaps_the_waiting_layout_even_after_a_refusal() {
    if isolated() {
        a_switch_swaps_the_waiting_layout(true).await;
    }
}

/// The change that is refused builds the stream again. The switch alone does not.
async fn a_switch_swaps_the_waiting_layout(is_refused_after: bool) {
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let inset = json!({"secondary_input_id":"rear","layout":"pip-bottom-left"});
    let edit = json!({"composition":inset});
    assert_eq!(change(&engine, edit).await, ConfigChangePhase::Applied);
    switch(&engine, "rear").await;
    if is_refused_after {
        let refused = change(&engine, json!({"input_mode":"uvc_h264"})).await;
        assert_eq!(refused, ConfigChangePhase::Reverted);
    }
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    assert_eq!(pending.projection.input_id.as_deref(), Some("rear"));
    let inset = pending.projection.composition.unwrap();
    assert_eq!(inset.secondary_input_id, "front");
    assert_eq!(inset.layout, CompositionLayout::PipBottomLeft);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_inset_can_move_when_only_the_main_camera_is_back() {
    if !isolated() {
        return;
    }
    ODD.set((1280, 720, 25)).unwrap();
    REAR_RATE.set(25).unwrap();
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let edit = json!({"composition":{"secondary_input_id":"rear","layout":"pip-top-left"}});
    assert_eq!(change(&engine, edit).await, ConfigChangePhase::Applied);
    unplugged(&engine, "rear", &both[1..]);
    assert_eq!(
        plugged_in_again(&engine, both[..1].to_vec()).await,
        (1280, 720)
    );
    let inset = json!({"secondary_input_id":"rear","layout":"pbp-left-right"});
    let edit = json!({"composition":inset,"framerate":25});
    assert_eq!(change(&engine, edit).await, ConfigChangePhase::Applied);
    assert_eq!(active(&engine), "front");
    let rate = matrix::pad(&engine, "front").unwrap().3;
    assert_eq!(rate, gst::Fraction::new(25, 1));
    assert_eq!(asked_after_a_while(&engine), None);
    both.swap(0, 1);
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    let resumed = pending.projection;
    assert_eq!(resumed.framerate, Some(25.0));
    assert_eq!(
        resumed.composition,
        Some(serde_json::from_value(inset).unwrap())
    );
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_latest_inset_returns_with_the_main_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let inset = json!({"secondary_input_id":"rear","layout":"pip-bottom-left","alpha":0.5});
    for edit in [json!({"composition":inset}), json!({"pipeline":"auto"})] {
        assert_eq!(change(&engine, edit).await, ConfigChangePhase::Applied);
        check_output(&engine, "rear", (1280, 720), "1280x720").await;
        assert_eq!(asked_after_a_while(&engine), None);
    }
    let refused = change(&engine, json!({"input_mode":"uvc_h264"})).await;
    assert_eq!(refused, ConfigChangePhase::Reverted);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    both[0].id = "front-2".into();
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    let resumed = pending.projection;
    assert_eq!(resumed.input_id.as_deref(), Some("front-2"));
    assert_eq!(
        resumed.composition,
        Some(serde_json::from_value(inset).unwrap())
    );
    assert_eq!(active(&engine), "rear");
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_inset_does_not_replace_the_waiting_layout() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720"});
    let (engine, both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let before = engine.inner.lock().counter;
    // A single pick exchanges roles. An explicit layout naming the same camera twice is invalid.
    let duplicate = json!({
        "input_id":"rear",
        "composition":{"secondary_input_id":"rear","layout":"pip-top-right"}
    });
    assert!(matches!(
        engine
            .change_config(serde_json::from_value(duplicate).unwrap())
            .await,
        Err(cerastream_ipc::error::EngineError::CaptureUnavailable { .. })
    ));
    assert_eq!(engine.inner.lock().counter, before);
    let unknown = json!({"secondary_input_id":"unknown","layout":"pip-top-left"});
    let pick = serde_json::from_value(json!({"composition":unknown})).unwrap();
    assert!(matches!(
        engine.change_config(pick).await,
        Err(cerastream_ipc::error::EngineError::CaptureUnavailable { .. })
    ));
    assert_eq!(engine.inner.lock().counter, before);
    for inset in [
        json!({"secondary_input_id":"rear","layout":"custom"}),
        json!({"secondary_input_id":"rear","layout":"pip-top-left","alpha":1.5}),
    ] {
        let edit = serde_json::from_value(json!({"composition":inset})).unwrap();
        assert!(matches!(
            engine.change_config(edit).await,
            Err(cerastream_ipc::error::EngineError::ParamsInvalid(_))
        ));
        assert_eq!(engine.inner.lock().counter, before);
        check_output(&engine, "rear", (1280, 720), "1280x720").await;
    }
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    // An inset-only edit cannot displace an explicitly selected main.
    let conflict = json!({"composition":{"secondary_input_id":"front","layout":"pip-top-right"}});
    assert!(matches!(
        engine
            .change_config(serde_json::from_value(conflict).unwrap())
            .await,
        Err(cerastream_ipc::error::EngineError::CaptureUnavailable { .. })
    ));
    assert_eq!(engine.inner.lock().counter, before);
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    assert_eq!(pending.projection.input_id.as_deref(), Some("front"));
    let inset = pending.projection.composition.unwrap();
    assert_eq!(inset.secondary_input_id, "rear");
    assert_eq!(inset.layout, CompositionLayout::PipTopRight);
    engine.stop(None).await.unwrap();
}
