use super::*;

/// The viewer opened A, detaching its video node. Only HDMI remains committed.
fn previewing(fixture: &Fixture) -> (Engine, DiscoveredDevice) {
    let hdmi = hdmi_capture_size::Hdmi::static_type();
    gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, hdmi).unwrap();
    let mode = CapsEntry::new("video/x-raw")
        .dims(1920, 1080)
        .framerate("60/1");
    let mut signal = DiscoveredDevice::video("HDMI", "/dev/video0").with_caps_entries(vec![mode]);
    signal.platform_hints.driver = Some("rk_hdmirx".into());
    let camera = bench(fixture.root());
    let engine = engine_with(fixture, vec![signal]);
    let before = std::sync::Mutex::new(registry_with(camera.clone()));
    let (publisher, _) = tokio::sync::broadcast::channel(16);
    let plan = engine.plan;
    engine.preview_leg.set_idle_builder(Box::new(move |id| {
        build_idle_preview_pipeline(&before, plan, &publisher, id, &Overrides::default(), None)
    }));
    assert_eq!(
        engine.preview_leg.activate(Some(A)),
        PreviewActivation::Active
    );
    assert_eq!(opened_ports(), [Some("5-1")]);
    (engine, camera)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_start_keeps_the_preview_camera_until_discovery_returns() {
    if !in_own_process(
        module_path!(),
        "ordinary_start_keeps_the_preview_camera_until_discovery_returns",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, camera) = previewing(&fixture);
    let params = uvc_start(&camera, "fixed", Some("off"));
    engine.start(params).await.unwrap();
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    // One preview, one readiness probe, one program open. No feed or GOP probe.
    assert_eq!(opened_ports(), [Some("5-1"); 3]);
    assert!(engine.inner.lock().rebuild_cameras.is_empty());
    engine.preview_leg.deactivate();
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_start_refuses_a_twin_reusing_the_preview_node() {
    if !in_own_process(
        module_path!(),
        "ordinary_start_refuses_a_twin_reusing_the_preview_node",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut camera) = previewing(&fixture);
    let registry = engine.device_registry();
    on_close(0, move || {
        replace_a_by_twin();
        camera.usb_attachment = UsbAttachment::for_node(&root(), &camera);
        assert!(camera.usb_attachment.is_some());
        let mut rows = registry.lock().unwrap();
        let now = Instant::now();
        rows.observe_video(camera, now);
        rows.flush(now);
    });
    let verdict = start(&engine, Some("off")).await;
    engine.preview_leg.deactivate();
    assert_eq!(verdict, changed());
    assert_eq!(opened_ports(), [Some("5-1")]);
    assert!(engine.inner.lock().rebuild_cameras.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_start_waits_for_preview_release_or_opens_nothing() {
    if !in_own_process(
        module_path!(),
        "ordinary_start_waits_for_preview_release_or_opens_nothing",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, camera) = previewing(&fixture);
    let (release, wait) = std::sync::mpsc::channel();
    on_close(0, move || {
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let error = engine
        .start(uvc_start(&camera, "fixed", Some("off")))
        .await
        .unwrap_err();
    engine.preview_leg.deactivate();
    release.send(()).unwrap();
    engine.preview_leg.enter_session().expect("reap preview");
    engine.preview_leg.end_session();
    assert!(
        matches!(error, EngineError::ParamsInvalid(ref message) if message.starts_with("preview-encoder-busy:")),
        "{error:?}"
    );
    assert_eq!(opened_ports(), [Some("5-1")]);
    assert!(engine.inner.lock().rebuild_cameras.is_empty());
}
