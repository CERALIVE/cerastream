use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiet_shutdown_requires_a_detached_camera_close_receipt() {
    for refuses_close in [true, false] {
        let (engine, _, server) = setup();
        let mut peer = Peer::connect(&server).await;
        let id = start_legacy(&server, &mut peer).await;
        let camera = refusing(false);
        camera.set_state(gst::State::Ready).unwrap();
        assert!(!engine.kept_capture.close(&camera));
        camera.imp().refuse.store(refuses_close, Ordering::Release);
        let (mut observer, _) = observe(&server).await;

        timeout(BOUND, engine.shutdown()).await.unwrap();
        let end = until(&mut observer, |frame| frame["last_end"]["stream_id"] == id).await;
        let state_at_end = camera.current_state();
        camera.imp().refuse.store(false, Ordering::Release);
        camera.set_state(gst::State::Null).unwrap();

        if refuses_close {
            assert_eq!(state_at_end, gst::State::Ready);
            assert_end(&end, &id, "quarantined", "engine");
            assert_view(&end, "stopping", Some(&id), false);
        } else {
            assert_eq!(state_at_end, gst::State::Null);
            assert_end(&end, &id, "released", "engine");
            assert_view(&end, "idle", None, true);
        }
    }
}

#[tokio::test]
async fn a_quarantined_current_legacy_session_sends_no_streaming_heartbeat() {
    gst::init().unwrap();
    let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.origin = Instant::now().checked_sub(Duration::from_secs(3)).unwrap();
    let engine = Arc::new(engine);
    counted(&engine);
    let server = Server::new(Arc::clone(&engine));
    let mut peer = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut peer).await;
    let bus = engine.bus.get().unwrap();
    let mut live = bus.subscribe();
    engine.liveness_status_tick();
    assert!(matches!(
        live.try_recv().unwrap().params,
        Event::Status {
            state: StreamState::Streaming,
            ..
        }
    ));
    engine.liveness_heartbeat_ms.store(0, Ordering::Relaxed);

    let _lifecycle = engine.lifecycle.lock().await;
    {
        let mut inner = engine.inner.lock();
        inner.record_untargeted_stop();
        engine.quarantine_current(&mut inner);
        assert!(inner.session.is_some(), "quarantine retains the old graph");
    }
    assert_end(&view(&server).await, &id, "quarantined", "client");
    let mut after = bus.subscribe();
    engine.liveness_status_tick();
    assert!(
        after.try_recv().is_err(),
        "a legacy observer saw a heartbeat after terminal quarantine"
    );
}
