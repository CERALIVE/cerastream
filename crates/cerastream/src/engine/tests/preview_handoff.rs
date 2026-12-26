use super::*;

#[test]
fn list_devices_keeps_the_camera_while_idle_preview_opens() {
    if !in_own_process(
        module_path!(),
        "list_devices_keeps_the_camera_while_idle_preview_opens",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let camera = bench(fixture.root());
    let engine = Arc::new(engine_with(&fixture, vec![camera]));
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    let before = engine.list_devices_result().devices;
    assert!(before.iter().any(|row| row.input_id == A));
    let observer = Arc::clone(&engine);
    let (send, receive) = std::sync::mpsc::channel();
    BUS.lock().as_mut().unwrap().on_open = Some(Box::new(move || {
        // The driver has detached, but the preview cannot finish PLAYING yet.
        *observer.device_registry_guard() = registry_with_devices(vec![]);
        send.send(observer.list_devices_result().devices).unwrap();
        replace_a_by_twin();
        send.send(observer.list_devices_result().devices).unwrap();
    }));

    assert_eq!(
        engine.preview_leg.activate(Some(A)),
        PreviewActivation::Active
    );
    assert_eq!(receive.try_recv().unwrap(), before);
    assert!(receive.try_recv().unwrap().is_empty(), "replacement");
    assert!(
        engine.list_devices_result().devices.is_empty(),
        "active twin"
    );
    engine.preview_leg.deactivate();
    assert!(engine.list_devices_result().devices.is_empty());
}

#[test]
fn unplug_during_open_stays_absent_after_activation() {
    if !in_own_process(
        module_path!(),
        "unplug_during_open_stays_absent_after_activation",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let camera = bench(fixture.root());
    let engine = engine_with(&fixture, vec![camera]);
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    let registry = engine.device_registry();
    BUS.lock().as_mut().unwrap().on_open = Some(Box::new(move || {
        *registry.lock().unwrap() = registry_with_devices(vec![]);
        unplug_a();
    }));
    assert_eq!(
        engine.preview_leg.activate(Some(A)),
        PreviewActivation::Active
    );
    assert!(
        engine.list_devices_result().devices.is_empty(),
        "unplug during open"
    );
    engine.preview_leg.deactivate();
    assert!(engine.list_devices_result().devices.is_empty());
}

#[test]
fn a_previewed_camera_is_listed_until_it_is_unplugged() {
    if !in_own_process(
        module_path!(),
        "a_previewed_camera_is_listed_until_it_is_unplugged",
    ) {
        return;
    }
    for unplug in [false, true] {
        let fixture = Fixture::new();
        let camera = bench(fixture.root());
        let engine = engine_with(&fixture, vec![camera]);
        engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
        let before = engine.list_devices_result().devices;
        assert!(before.iter().any(|row| row.input_id == A));
        assert_eq!(
            engine.preview_leg.activate(Some(A)),
            PreviewActivation::Active
        );
        *engine.device_registry_guard() = registry_with_devices(vec![]);
        assert_eq!(engine.list_devices_result().devices, before);
        if unplug {
            unplug_a();
            assert!(
                engine.list_devices_result().devices.is_empty(),
                "unplug after activation"
            );
        }
        engine.preview_leg.deactivate();
        if !unplug {
            assert_eq!(engine.list_devices_result().devices, before, "just closed");
            unplug_a();
        }
        assert!(engine.list_devices_result().devices.is_empty());
    }
}

/// Another camera gets the number of the previewed one. Both are listed, the preview stays where
/// it is, and the other one can be previewed by its listed name.
#[test]
fn a_camera_that_gets_the_previewed_ones_number_is_listed_beside_it() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_gets_the_previewed_ones_number_is_listed_beside_it",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = engine_with(&fixture, vec![bench(fixture.root())]);
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    let preview = |id: &str| engine.preview_leg.activate(Some(id));
    assert_eq!(preview(A), PreviewActivation::Active);
    let other = super::number_taken::taker(&["video/x-h264"]);
    *engine.device_registry_guard() = registry_with_devices(vec![other]);
    let rows = engine.list_devices_result().devices.into_iter();
    let mut rows: Vec<_> = rows
        .map(|row| (row.physical_group_id.unwrap(), row.input_id))
        .collect();
    rows.sort();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], ("usb:5-1".into(), A.into()));
    assert_eq!(preview(A), PreviewActivation::Active);
    assert_eq!(opened_ports(), [Some("5-1")], "still A");
    assert_eq!(preview(&rows[1].1), PreviewActivation::Active);
    assert_eq!(opened_ports(), [Some("5-1"), Some("8-1")]);
    // The preview has just closed A, which has no number yet.
    assert_eq!(preview(A), PreviewActivation::Active);
    assert_eq!(opened_ports()[2..], [Some("5-1")], "A again");
    // Discovery has the other one under the number alone. The viewer still asks for the name.
    engine.preview_leg.deactivate();
    assert_eq!(preview(&rows[1].1), PreviewActivation::Active);
    assert_eq!(opened_ports()[3..], [Some("8-1")]);
    engine.preview_leg.deactivate();
}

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
    assert!(engine.inner.lock().start_picks.is_empty());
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
    assert!(engine.inner.lock().start_picks.is_empty());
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
    assert!(engine.inner.lock().start_picks.is_empty());
}
