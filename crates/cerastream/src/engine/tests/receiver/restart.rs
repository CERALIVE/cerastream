use super::*;

// The caller owns the next Start request. Capture it before Switch, including
// its own listening socket. No current_params or preview geometry as input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switched_size_then_rate_end_at_stop_and_native_sixty_returns() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    OWN.set(&[HD]).unwrap();
    REAR.set(FULL).unwrap();
    REAR_RATE.set(60).unwrap();
    record_sizes(&[HD, FULL]);
    camera_pictures::TAGS.set(()).unwrap();
    camera_pictures::watch(&[(0, HD), (1, FULL)]);
    camera_pictures::expect(vec![(1, Look::one(0))]);
    let engine = Arc::new(fixture.routed_engine(AudioBackend::Alsa));
    *engine.device_registry_guard() = registry_with_devices(vec![
        device("front", "serial-A", &[HD]),
        device("rear", "serial-B", &[FULL]),
    ]);
    let epoch = Instant::now();
    let receiver = Receiver::measured();
    let next = Receiver::listen();
    let saved=serde_json::to_vec(&json!({"pipeline":"usb_mjpeg","input_id":"rear","resolution":"1920x1080","framerate":60,"video_passthrough":"off",
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"},"audio":{"mode":"default","codec":"aac"},
        "srt":{"host":"127.0.0.1","port":next.port,"latency_ms":200}})).unwrap();
    launch_as(&engine,json!({"pipeline":"usb_mjpeg","resolution":"1280x720","failover_rate_policy":"retime","picture_shape":null,
        "audio":{"mode":"default","codec":"aac"},"srt":{"host":"127.0.0.1","port":receiver.port,"latency_ms":200}})).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    check_jpeg(&engine, "front", HD, "1280x720", 30).await;
    let mut phases = vec![(receiver.phase(&engine, 36), 0, "1280x720", 30, 30)];
    camera_pictures::expect(vec![(1, Look::one(1))]);
    switch(&engine, "rear").await;
    check_jpeg(&engine, "rear", FULL, "1280x720", 30).await;
    phases.push((receiver.phase(&engine, 36), 1, "1280x720", 30, 60));
    for (attempt, delta, rate) in [
        (
            "size",
            json!({"stream_id":stream.0,"attempt_id":"size","resolution":"1920x1080"}),
            30,
        ),
        (
            "rate",
            json!({"stream_id":stream.0,"attempt_id":"rate","framerate":25}),
            25,
        ),
    ] {
        let result = engine
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap();
        assert_eq!(result.attempt_id, attempt);
        assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
        assert_eq!(result.state, StreamState::Streaming);
        assert_eq!(engine.inner.lock().current_stream().as_ref(), Some(&stream));
        check_jpeg(&engine, "rear", FULL, "1920x1080", rate).await;
        phases.push((receiver.phase(&engine, 36), 1, "1920x1080", rate, 60));
    }
    let first = receiver.stop_and_finish(&engine, epoch).await;
    camera_pictures::none_was_wrong().unwrap();
    let next = next.measure();
    let started = engine
        .start(serde_json::from_slice(&saved).unwrap())
        .await
        .unwrap();
    assert_eq!(started.state, StreamState::Streaming);
    assert_ne!(engine.inner.lock().current_stream().unwrap().0, stream.0);
    let fresh = next.phase(&engine, 72);
    check_jpeg(&engine, "rear", FULL, "1920x1080", 60).await;
    let second = next.stop_and_finish(&engine, epoch).await;
    assert_eq!(first.graphs(), 3);
    assert_eq!(second.graphs(), 1);
    camera_pictures::none_was_wrong().unwrap();
    for i in 0..2 {
        assert!(camera_pictures::sent(i) <= camera_pictures::LIMIT);
    }
    verify(&first, camera_pictures::picture, &phases);
    verify(
        &second,
        camera_pictures::picture,
        &[(fresh, 1, "1920x1080", 60, 60)],
    );
}
