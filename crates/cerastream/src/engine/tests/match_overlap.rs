use super::*;
use crate::engine::srt_ingest_standby_tests::{match_network, params};

fn change() -> cerastream_ipc::messages::ChangeConfigParams {
    serde_json::from_value(
        json!({"pipeline":"libuvch264","input_id":"rear","picture_shape":"match-feed"}),
    )
    .unwrap()
}

/// Returns once the refused reader has confirmed its close, by `until` at the latest.
async fn reader_retired(engine: &Engine, until: Instant) {
    let slot = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .native
        .inputs
        .clone();
    let settled = tokio::task::spawn_blocking(move || slot.settle(until));
    assert!(settled.await.unwrap(), "the reader never closed its camera");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_extra_reader_cannot_retire_the_working_camera_on_apply() {
    if !in_own_process(
        "match_feed::overlap::a_failed_extra_reader_cannot_retire_the_working_camera_on_apply",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut params) = camera(&fixture, "width=320,height=240", "x264enc");
    params.picture_shape = Some(PictureShape::Widescreen);
    CAMERA.lock().as_mut().unwrap().row = None;
    engine.start(params).await.unwrap();
    let (before, video) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (
            session.pipeline.clone(),
            session.switch.as_ref().unwrap().static_pad("src").unwrap(),
        )
    };
    let rear = engine.device_registry_guard().get("rear").unwrap().clone();
    let extra = DiscoveredDevice {
        id: "extra".into(),
        ..rear.clone()
    };
    *engine.device_registry_guard() = registry_with_devices(vec![rear, extra]);
    let (seen, release) = block(gst::StateChange::PausedToReady);
    let read = engine.change_config(
        serde_json::from_value(json!({"input_id":"extra","picture_shape":"match-feed"})).unwrap(),
    );
    tokio::pin!(read);
    tokio::select! {
        result = &mut read => panic!("no extra reader: {result:?}"),
        result = timeout(LIMIT,seen) => result.unwrap().unwrap(),
    }
    let error = timeout(LIMIT, read).await.unwrap().unwrap_err();
    assert_eq!(
        error.rpc_data(),
        Some(json!({"reason":"no-picture-to-match"}))
    );
    let opens = OPENS.load(Ordering::SeqCst);
    let vertical = || {
        engine.change_config(serde_json::from_value(json!({"picture_shape":"vertical"})).unwrap())
    };
    let refused = vertical().await;
    let preserved = engine
        .inner
        .lock()
        .session
        .as_ref()
        .is_some_and(|s| s.pipeline == before && s.active == "rear");
    let (sent, frame) = tokio::sync::oneshot::channel();
    let sent = parking_lot::Mutex::new(Some(sent));
    video
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = sent.lock().take().unwrap().send(());
            gst::PadProbeReturn::Remove
        })
        .unwrap();
    let flowing = timeout(Duration::from_secs(1), frame).await;
    release.send(()).unwrap();
    assert!(
        matches!(refused, Err(EngineError::AlreadyStreaming)),
        "later Apply: {refused:?}, graph preserved: {preserved}"
    );
    assert!(preserved && matches!(flowing, Ok(Ok(()))));
    assert_eq!(OPENS.load(Ordering::SeqCst), opens);
    let until = Instant::now() + LIMIT;
    reader_retired(&engine, until).await;
    let applied = tokio::time::timeout_at(until.into(), vertical())
        .await
        .unwrap()
        .unwrap();
    let active = started(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(applied.phase, ConfigChangePhase::Applied);
    assert_eq!(active.active_input.as_deref(), Some("rear"));
    assert_eq!(active.resolution, "1080x1920");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_close_refuses_before_teardown_then_allows_a_fresh_read() {
    if !in_own_process(
        "match_feed::overlap::delayed_close_refuses_before_teardown_then_allows_a_fresh_read",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = camera(&fixture, "width=320,height=240", "x264enc");
    let device = engine.device_registry_guard().get("rear").unwrap().clone();
    CAMERA.lock().as_mut().unwrap().returns_as = Some(device);
    engine.start(race_start_params()).await.unwrap();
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
    let before = pipeline();
    let (seen, release) = block(gst::StateChange::PausedToReady);
    let applying = engine.change_config(change());
    tokio::pin!(applying);
    tokio::select! {
        result = &mut applying => panic!("no camera read: {result:?}"),
        result = timeout(LIMIT, seen) => result.unwrap().unwrap(),
    }
    let error = timeout(LIMIT, applying).await.unwrap().unwrap_err();
    assert_eq!(
        error.rpc_data(),
        Some(json!({"reason":"no-picture-to-match"}))
    );
    assert_eq!(pipeline(), before);
    assert_eq!(OPENS.load(Ordering::SeqCst), 1);
    release.send(()).unwrap();
    reader_retired(&engine, Instant::now() + LIMIT).await;
    let result = engine.change_config(change()).await.unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(result.locked_size.as_deref(), Some("1440x1080"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publisher_loss_during_another_read_still_enters_standby() {
    if !in_own_process(
        "match_feed::overlap::publisher_loss_during_another_read_still_enters_standby",
    ) {
        return;
    }
    let (_lease, port) = match_network::listener();
    let publisher = match_network::white(port, 320, 240);
    let fixture = Fixture::new();
    let (engine, _) = camera(&fixture, "width=320,height=240", "x264enc");
    engine.start(params("srt")).await.unwrap();
    let graph = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .clone();
    let (seen, release) = block(gst::StateChange::ReadyToPaused);
    let applying = engine.change_config(change());
    tokio::pin!(applying);
    tokio::select! {
        result = &mut applying => panic!("no read: {result:?}"),
        result = timeout(LIMIT, seen) => result.unwrap().unwrap(),
    }
    drop(publisher);
    let mut ticks = tokio::time::interval(Duration::from_millis(50));
    timeout(LIMIT, async {
        while started(&engine).active_input.as_deref() != Some(STANDBY_LEG_ID) {
            ticks.tick().await;
            engine.network_ingest_tick();
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    let error = applying.await.unwrap_err();
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        graph
    );
    engine.stop(None).await.unwrap();
    assert_eq!(
        error.rpc_data(),
        Some(json!({"reason":"srt-input-unavailable"}))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_lock_does_not_probe_a_different_shape() {
    if !in_own_process("match_feed::overlap::restoring_a_lock_does_not_probe_a_different_shape") {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut request) = camera(&fixture, "width=640,height=360", "x264enc");
    request.locked_size = Some("1440x1080".into());
    let started = engine.start(request).await.unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(started.locked_size.as_deref(), Some("1440x1080"));
    assert_eq!(OPENS.load(Ordering::SeqCst), 2, "only readiness and live");
}
