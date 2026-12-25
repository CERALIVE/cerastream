use super::*;
use cerastream_ipc::error::CaptureCause;

async fn refuse_auto(delta: serde_json::Value, rear: &str, selected: &str) {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start_with(&fixture, rear, (1280, 720)).await;
    let pipeline = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .pipeline
            .clone()
    };
    let graph = pipeline();
    let opens = OPENS.load(Ordering::SeqCst);
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await;
    let unchanged = pipeline() == graph;
    let extra = OPENS.load(Ordering::SeqCst) - opens;
    check(&engine, "front", (1080, 1920)).await;
    engine.stop(None).await.unwrap();
    let Err(EngineError::CaptureUnavailable { capture_causes, .. }) = result else {
        panic!("expected preflight refusal for {selected}: {result:?}, graph unchanged={unchanged}, extra opens={extra}")
    };
    assert_eq!(capture_causes.len(), 1);
    assert_eq!(capture_causes[0].device, selected);
    assert_eq!(capture_causes[0].cause, CaptureCause::UnsupportedFormat);
    assert!(unchanged);
    assert_eq!(extra, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_refuses_rate_before_teardown() {
    refuse_auto(
        json!({"input_id":null,"pipeline":"auto","framerate":25}),
        "backup",
        "backup",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_refuses_size_before_teardown() {
    refuse_auto(
        json!({"input_id":null,"pipeline":"auto","resolution":"852x480"}),
        "backup",
        "backup",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_owner_rejects_unsupported_rate_without_restarting() {
    refuse_auto(
        json!({"input_id":null,"pipeline":"auto","framerate":25}),
        "rear",
        "front",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shape_only_reuses_the_opened_tuple_without_a_start_field() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start(&fixture, (1280, 720)).await;
    {
        let mut inner = engine.inner.lock();
        inner.current_params.as_mut().unwrap().source_orientation = None;
        inner.intent.intended.as_mut().unwrap().source_orientation = None;
    }
    let result = engine
        .change_config(serde_json::from_value(json!({"picture_shape":"widescreen"})).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    check_output(&engine, "front", (1080, 1920), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_pick_does_not_lower_the_original_cameras_ceiling() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start_with(&fixture, "backup", (1280, 720)).await;
    let delta = json!({"input_id":null,"pipeline":"auto","resolution":"1280x720"});
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    check_output(&engine, "backup", (1280, 720), "720x1280").await;
    switch(&engine, "front").await;
    check_output(&engine, "front", (1080, 1920), "720x1280").await;
    engine.stop(None).await.unwrap();
}

async fn wait_pad(engine: &Engine, id: &str, expected: (u32, u32, f64)) {
    let mode = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mode = engine
                .inner
                .lock()
                .session
                .as_ref()
                .unwrap()
                .legs
                .iter()
                .find(|leg| leg.id == id && leg.is_capture)
                .and_then(crate::engine::session_switch::negotiated_capture_mode);
            if let Some(mode) = mode {
                break mode;
            }
            // A pass skips the camera while its old connection is still closing.
            engine.capture_rebind_tick();
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let ctx = session.rebind.as_ref().unwrap();
        panic!(
            "{id} did not rejoin: opens={} degraded={:?} committed={:?} causes={:?} legs={:?}",
            OPENS.load(Ordering::SeqCst),
            session.degraded_inputs,
            ctx.committed_at,
            ctx.capture_causes,
            session
                .legs
                .iter()
                .filter(|l| l.is_capture)
                .map(|l| (
                    &l.id,
                    crate::engine::session_switch::negotiated_capture_mode(l)
                ))
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(mode, expected, "{id} negotiated camera mode");
}

async fn replacement_first(direct: bool) {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, rear) = start(&fixture, (1920, 1080)).await;
    switch(&engine, "rear").await;
    *engine.device_registry_guard() = registry_with(rear.clone());
    engine.capture_rebind_tick();
    let c = device("front", "serial-C", &BOTH);
    *engine.device_registry_guard() = registry_with_devices(vec![rear.clone(), c.clone()]);
    engine.capture_rebind_tick();
    wait_pad(&engine, "front", (1920, 1080, 30.)).await;
    if direct {
        apply(&engine, json!({"input_id":"front"})).await;
    } else {
        switch(&engine, "front").await;
    }
    check(&engine, "front", (1920, 1080)).await;
    let delta = json!({"picture_shape":"widescreen"});
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(result.locked_size.as_deref(), Some("1920x1080"));
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    let a = device("returned", "serial-A", &BOTH);
    *engine.device_registry_guard() = registry_with_devices(vec![rear, c, a]);
    engine.capture_rebind_tick();
    wait_pad(&engine, "returned", (1080, 1920, 30.)).await;
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    apply(&engine, json!({"picture_shape":"vertical"})).await;
    check(&engine, "front", (1920, 1080)).await;
    switch(&engine, "returned").await;
    check(&engine, "returned", (1080, 1920)).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shape_only_on_reused_node_preserves_c_and_later_portrait_a() {
    replacement_first(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_apply_on_reused_node_preserves_c_and_later_portrait_a() {
    replacement_first(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_can_itself_renumber_before_the_original_returns() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, rear) = start(&fixture, (1920, 1080)).await;
    switch(&engine, "rear").await;
    for id in ["front", "moved-c"] {
        *engine.device_registry_guard() = registry_with(rear.clone());
        engine.capture_rebind_tick();
        *engine.device_registry_guard() =
            registry_with_devices(vec![rear.clone(), device(id, "serial-C", &BOTH)]);
        engine.capture_rebind_tick();
        wait_pad(&engine, id, (1920, 1080, 30.)).await;
    }
    *engine.device_registry_guard() = registry_with_devices(vec![
        rear,
        device("moved-c", "serial-C", &BOTH),
        device("returned", "serial-A", &BOTH),
    ]);
    engine.capture_rebind_tick();
    wait_pad(&engine, "returned", (1080, 1920, 30.)).await;
    check(&engine, "rear", (1920, 1080)).await;
    engine.stop(None).await.unwrap();
}

/// Both cameras are lost and return with their numbers swapped. The turned picture belongs to
/// the camera and not to its number, and so does the input the next change starts from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turned_camera_keeps_its_settings_when_two_lost_cameras_swap_numbers() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = start_with(&fixture, "side", (1920, 1080)).await;
    *engine.device_registry_guard() = registry_with_devices(vec![]);
    engine.capture_rebind_tick();
    *engine.device_registry_guard() = registry_with_devices(vec![
        device("front", "serial-B", &[(1920, 1080)]),
        device("side", "serial-A", &BOTH),
    ]);
    let lost = || {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let cameras = session.legs.iter().filter(|leg| leg.is_capture);
        (cameras.count(), session.degraded_inputs.clone())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while lost().0 < 2 {
            engine.capture_rebind_tick();
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("a camera did not return: {:?}", lost()));
    assert!(lost().1.is_empty(), "still waits for {:?}", lost().1);
    wait_pad(&engine, "side", (1080, 1920, 30.)).await;
    wait_pad(&engine, "front", (1920, 1080, 30.)).await;
    check(&engine, "side", (1080, 1920)).await;
    apply(&engine, json!({"picture_shape":"vertical"})).await;
    check(&engine, "side", (1080, 1920)).await;
    engine.stop(None).await.unwrap();
}
