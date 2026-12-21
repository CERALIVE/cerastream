use super::*;
use crate::engine::srt_ingest_standby_tests::{match_network, params};

fn change() -> cerastream_ipc::messages::ChangeConfigParams {
    serde_json::from_value(
        json!({"pipeline":"libuvch264","input_id":"rear","picture_shape":"match-feed"}),
    )
    .unwrap()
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
    let slot = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .native
        .inputs
        .clone();
    timeout(LIMIT, async {
        while !slot.released() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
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
