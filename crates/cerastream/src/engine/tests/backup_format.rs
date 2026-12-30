use super::*;
use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
use crate::engine::tests::live_apply_camera_return::run_pending;

const HD: (u32, u32) = (1280, 720);
const FULL: (u32, u32) = (1920, 1080);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapting_to_mjpeg_keeps_the_picture_until_h264_returns() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    let front = dual_format(BOTH);
    let rear = device("rear", "serial-B", &[HD]);
    REAR.set(HD).unwrap();
    for choice in [
        json!({"pipeline":"libuvch264"}),
        json!({"pipeline":"auto","input_mode":"uvc_h264"}),
        json!({"pipeline":"libuvch264","input_mode":"uvc_h264"}),
    ] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        takeover(&engine, choice, rear.clone()).await;
        assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
        restore(&engine, front.clone(), rear.clone()).await;
        assert_eq!(pad(&engine, "front").unwrap().0, AVC);
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapting_to_h264_keeps_the_picture_until_mjpeg_returns() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, [(720, 1280), HD]);
    let front = device("front", "serial-A", &[FULL]);
    let mut rear =
        DiscoveredDevice::video("rear", "rear")
            .with_caps_entries(vec![CapsEntry::new(AVC).dims(1280, 720).framerate("30/1")]);
    rear.serial = Some("serial-B".into());
    rear.platform_hints = dual_format(BOTH).platform_hints;
    LOST.store(true, Ordering::SeqCst);
    for choice in [
        json!({"pipeline":"v4l_mjpeg"}),
        json!({"pipeline":"auto","input_mode":"mjpeg"}),
        json!({"pipeline":"v4l_mjpeg","input_mode":"mjpeg"}),
    ] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        takeover(&engine, choice, rear.clone()).await;
        assert_eq!(pad(&engine, "rear").unwrap().0, AVC);
        restore(&engine, front.clone(), rear.clone()).await;
        assert_eq!(pad(&engine, "front").unwrap().0, JPEG);
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applying_a_rate_while_adaptation_is_queued_keeps_the_backup_format() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    let front = dual_format(BOTH);
    let rear = device("rear", "serial-B", &[HD]);
    REAR.set(HD).unwrap();
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
    let choice = json!({"pipeline":"libuvch264","input_mode":"uvc_h264"});
    queue_adaptation(&engine, choice, rear.clone()).await;
    let delta = serde_json::from_value(json!({"framerate":30})).unwrap();
    let result = engine.change_config(delta).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    run_pending(&engine).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    restore(&engine, front, rear).await;
    assert_eq!(pad(&engine, "front").unwrap().0, AVC);
    engine.stop(None).await.unwrap();
}

async fn queue_adaptation(
    engine: &Arc<Engine>,
    mut choice: serde_json::Value,
    rear: DiscoveredDevice,
) {
    choice["picture_shape"] = json!(null);
    launch_as(engine, choice).await;
    check_output(engine, "front", FULL, "1920x1080").await;
    lose_front(engine, rear).await;
}

async fn lose_front(engine: &Arc<Engine>, rear: DiscoveredDevice) {
    let held = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        legs.iter()
            .find(|leg| leg.id == "front" && leg.held_device.is_some())
            .map(|leg| leg.elements[0].clone())
    };
    if let Some(source) = held {
        CaptureErrorRouter::live(Arc::clone(&engine.inner))
            .route(Some(source.upcast_ref()), "read failed");
    }
    *engine.device_registry_guard() = registry_with(rear);
    engine.capture_rebind_tick();
    check_output(engine, "rear", HD, "1920x1080").await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(6));
}

async fn takeover(engine: &Arc<Engine>, choice: serde_json::Value, rear: DiscoveredDevice) {
    queue_adaptation(engine, choice, rear).await;
    run_pending(engine).await;
    check_output(engine, "rear", HD, "1280x720").await;
}

async fn restore(engine: &Arc<Engine>, front: DiscoveredDevice, rear: DiscoveredDevice) {
    rejoin(engine, front, rear).await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    run_pending(engine).await;
    check_output(engine, "front", FULL, "1920x1080").await;
}

async fn rejoin(engine: &Arc<Engine>, front: DiscoveredDevice, rear: DiscoveredDevice) {
    *engine.device_registry_guard() = registry_with_devices(vec![rear, front]);
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pad(engine, "front").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picked camera reopened");
}

fn pair(fixture: &Fixture, front: &DiscoveredDevice) -> (Arc<Engine>, DiscoveredDevice) {
    let engine = rig(fixture, BOTH);
    REAR.set(HD).unwrap();
    let rear = device("rear", "serial-B", &[HD]);
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
    (engine, rear)
}

async fn applied(engine: &Engine, delta: serde_json::Value) {
    let result = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
}

async fn still_chosen(engine: &Arc<Engine>, id: &str, output: &str, rate: i32) {
    let size = if id == "rear" { HD } else { FULL };
    check_jpeg(engine, id, size, output, rate).await;
    engine.settled_rebind_tick();
    own_size::after_a_while(engine);
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    assert!(engine.inner.lock().intent.pending.is_none());
    check_jpeg(engine, id, size, output, rate).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_neither_camera_has_is_applied_on_the_switched_adapted_backup() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = device("front", "serial-A", &[FULL]);
    let (engine, rear) = pair(&fixture, &front);
    takeover(&engine, json!({"pipeline":"usb_mjpeg"}), rear.clone()).await;
    rejoin(&engine, front, rear).await;
    switch(&engine, "rear").await;
    check_jpeg(&engine, "rear", HD, "1280x720", 30).await;
    let edits = [
        json!({"framerate":25}),
        json!({"pipeline":"usb_mjpeg","framerate":25}),
        json!({"resolution":"1280x720","framerate":25}),
    ];
    // Replay the original consecutive edits, then exercise each repeat from 30 too.
    for first in 0..edits.len() {
        for delta in &edits[first..] {
            applied(&engine, delta.clone()).await;
            still_chosen(&engine, "rear", "1280x720", 25).await;
        }
        applied(&engine, json!({"framerate":30})).await;
        still_chosen(&engine, "rear", "1280x720", 30).await;
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_only_the_other_camera_has_is_applied_after_switch_to_the_backup() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    OWN.set(&[FULL]).unwrap();
    ODD.set((1920, 1080, 25)).unwrap();
    let front = device("front", "serial-A", &[FULL]);
    let (engine, rear) = pair(&fixture, &front);
    for adapted in [true, false] {
        for delta in [
            json!({"framerate":25}),
            json!({"framerate":25,"input_id":"rear"}),
        ] {
            *engine.device_registry_guard() =
                registry_with_devices(vec![front.clone(), rear.clone()]);
            let choice = json!({"pipeline":"usb_mjpeg","picture_shape":null});
            let output = if adapted {
                takeover(&engine, choice, rear.clone()).await;
                rejoin(&engine, front.clone(), rear.clone()).await;
                "1280x720"
            } else {
                launch_as(&engine, choice).await;
                "1920x1080"
            };
            switch(&engine, "rear").await;
            check_jpeg(&engine, "rear", HD, output, 30).await;
            let repeats_name = delta.get("input_id").is_some();
            applied(&engine, delta).await;
            still_chosen(&engine, "rear", output, 25).await;
            if !repeats_name {
                applied(&engine, json!({"framerate":25,"input_id":"rear"})).await;
                still_chosen(&engine, "rear", output, 25).await;
            }
            engine.stop(None).await.unwrap();
        }
    }
}

#[path = "receiver/cameras.rs"]
mod receiver;

fn front_alone_offers_25(fixture: &Fixture) -> (Arc<Engine>, DiscoveredDevice, DiscoveredDevice) {
    OWN.set(&[FULL]).unwrap();
    ODD.set((1920, 1080, 25)).unwrap();
    let front = device("front", "serial-A", &[FULL]);
    let (engine, rear) = pair(fixture, &front);
    (engine, front, rear)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_mjpeg_with_a_rate_keeps_the_temporary_backup() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, front, rear) = front_alone_offers_25(&fixture);
    for delta in [
        json!({"framerate":25}),
        json!({"input_mode":"mjpeg","framerate":25}),
    ] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        let choice = json!({"pipeline":"auto","input_mode":"mjpeg"});
        takeover(&engine, choice, rear.clone()).await;
        rejoin(&engine, front.clone(), rear.clone()).await;
        let (media, w, h, fps) = pad(&engine, "front").unwrap();
        assert_eq!(
            (media.as_str(), w, h, fps),
            (JPEG, 1920, 1080, gst::Fraction::new(30, 1))
        );
        check_jpeg(&engine, "rear", HD, "1280x720", 30).await;
        applied(&engine, delta).await;
        check_jpeg(&engine, "rear", HD, "1280x720", 25).await;
        engine.stop(None).await.unwrap();
    }
}

// Without a requested size there is no planned active_source. The switch
// roster reports the negotiated camera tuple even on that first graph.
async fn check_default_start(engine: &Engine, id: &str, size: (u32, u32)) {
    let (media, w, h, fps) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(mode) = pad(engine, id) {
                break mode;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the camera negotiated before Apply");
    assert_eq!(media, JPEG);
    assert_eq!((u32::try_from(w).unwrap(), u32::try_from(h).unwrap()), size);
    assert_eq!(fps, gst::Fraction::new(30, 1));
    let active = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .active_encode();
    assert_eq!(active.active_input.as_deref(), Some(id));
    let targets = active.switch_targets.unwrap();
    let source = targets.iter().find(|t| t.input_id == id).unwrap();
    assert_eq!(source.source_width, Some(size.0));
    assert_eq!(source.source_height, Some(size.1));
    assert_eq!(source.source_framerate, Some(30.0));
    check_program(engine, "1920x1080", 30);
}

async fn rate_after_default_start(delta: serde_json::Value) {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _, _) = front_alone_offers_25(&fixture);
    let choice = json!({"pipeline":"usb_mjpeg","picture_shape":null,"resolution":null});
    launch_as(&engine, choice).await;
    check_default_start(&engine, "front", FULL).await;
    switch(&engine, "rear").await;
    check_default_start(&engine, "rear", HD).await;
    applied(&engine, delta).await;
    check_jpeg(&engine, "rear", HD, "1920x1080", 25).await;
    crate::engine::tests::live_apply_camera_return::rebuild(&engine).await;
    check_jpeg(&engine, "rear", HD, "1920x1080", 25).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_after_switch_keeps_the_default_program_size() {
    rate_after_default_start(json!({"framerate":25})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_the_switched_id_with_a_rate_keeps_the_default_program_size() {
    rate_after_default_start(json!({"framerate":25,"input_id":"rear"})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_restores_mjpeg_after_switching_to_a_returned_dual_format_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let mut front = dual_format(BOTH);
    // The recorded source has no physical USB node to wait for.
    front.platform_hints = Default::default();
    let (engine, rear) = pair(&fixture, &front);
    for (choice, first) in [
        (
            json!({"pipeline":"usb_mjpeg","input_mode":"mjpeg"}),
            json!({"framerate":30}),
        ),
        (
            json!({"pipeline":"auto","input_mode":"mjpeg"}),
            json!({"resolution":"1280x720"}),
        ),
        (
            json!({"pipeline":"usb_mjpeg"}),
            json!({"pipeline":"usb_mjpeg"}),
        ),
    ] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        takeover(&engine, choice, rear.clone()).await;
        rejoin(&engine, front.clone(), rear.clone()).await;
        switch(&engine, "front").await;
        check_output(&engine, "front", FULL, "1280x720").await;
        let (media, w, h, fps) = pad(&engine, "front").unwrap();
        assert!(matches!(media.as_str(), JPEG | AVC), "{media}");
        assert_eq!((w, h, fps), (1920, 1080, gst::Fraction::new(30, 1)));
        for delta in [first, json!({"resolution":"1280x720"})] {
            applied(&engine, delta).await;
            still_chosen(&engine, "front", "1280x720", 30).await;
        }
        engine.stop(None).await.unwrap();
    }
}

/// The backup has neither the set size nor the picked camera's format. An automatic source keeps it on air,
/// both while the adaptation is queued and once the stream has adapted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_keeps_the_mjpeg_backup_and_the_return_to_h264() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = dual_format(BOTH);
    let (engine, rear) = pair(&fixture, &front);
    let choice = json!({"pipeline":"libuvch264"});
    for queued in [true, false] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        queue_adaptation(&engine, choice.clone(), rear.clone()).await;
        if !queued {
            run_pending(&engine).await;
        }
        applied(&engine, json!({"pipeline":"auto"})).await;
        if queued {
            check_output(&engine, "rear", HD, "1920x1080").await;
            run_pending(&engine).await;
        }
        check_output(&engine, "rear", HD, "1280x720").await;
        assert_eq!(pad(&engine, "rear").unwrap().0, JPEG, "queued: {queued}");
        restore(&engine, front.clone(), rear.clone()).await;
        assert_eq!(pad(&engine, "front").unwrap().0, AVC, "queued: {queued}");
        engine.stop(None).await.unwrap();
    }
}

/// The stream adapted to the backup, and the picked camera is back without the backup's size. The operator
/// names it. It is on air at once, at a size of its own and in the format that was set for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn naming_the_returned_camera_opens_it_in_the_format_set_for_it() {
    if !isolated() {
        return;
    }
    AVC_LACKS.set(HD).unwrap();
    let fixture = Fixture::new();
    let front = dual_format(BOTH);
    let (engine, rear) = pair(&fixture, &front);
    let choice = json!({"pipeline":"libuvch264","input_mode":"uvc_h264"});
    for delta in [
        json!({"input_id":"front"}),
        json!({"input_id":"front","pipeline":"libuvch264"}),
        json!({"input_id":"front","pipeline":"auto"}),
    ] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), rear.clone()]);
        takeover(&engine, choice.clone(), rear.clone()).await;
        rejoin(&engine, front.clone(), rear.clone()).await;
        applied(&engine, delta.clone()).await;
        check_output(&engine, "front", FULL, "1280x720").await;
        assert_eq!(pad(&engine, "front").unwrap().0, AVC, "{delta}");
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resizing_after_switch_does_not_restore_the_oriented_cameras_h264_format() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, BOTH);
    OWN.set(&[FULL, HD]).unwrap();
    let rear = device("rear", "serial-B", &[FULL, HD]);
    *engine.device_registry_guard() = registry_with_devices(vec![dual_format(BOTH), rear]);
    let choice = json!({
        "pipeline":"auto","input_mode":"uvc_h264","source_orientation":"landscape","picture_shape":null
    });
    launch_as(&engine, choice).await;
    check_output(&engine, "front", FULL, "1920x1080").await;
    assert_eq!(pad(&engine, "front").unwrap().0, AVC);
    switch(&engine, "rear").await;
    check_output(&engine, "rear", FULL, "1920x1080").await;
    applied(&engine, json!({"resolution":"1280x720"})).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_keeps_the_returned_camera_switched_to_before_automatic_restore() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = device("front", "serial-A", &[FULL]);
    let (engine, rear) = pair(&fixture, &front);
    takeover(&engine, json!({"pipeline":"usb_mjpeg"}), rear.clone()).await;
    rejoin(&engine, front, rear).await;
    switch(&engine, "front").await;
    check_output(&engine, "front", FULL, "1280x720").await;
    for delta in [json!({"framerate":30}), json!({"resolution":"1280x720"})] {
        applied(&engine, delta).await;
        check_output(&engine, "front", FULL, "1280x720").await;
        assert_eq!(pad(&engine, "front").unwrap().0, JPEG);
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_the_pipeline_after_adaptation_keeps_the_backup_and_return() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = device("front", "serial-A", &[FULL]);
    let (engine, rear) = pair(&fixture, &front);
    takeover(&engine, json!({"pipeline":"usb_mjpeg"}), rear.clone()).await;
    applied(&engine, json!({"pipeline":"usb_mjpeg","framerate":30})).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    restore(&engine, front.clone(), rear.clone()).await;
    engine.stop(None).await.unwrap();

    *engine.device_registry_guard() = registry_with_devices(vec![front, rear.clone()]);
    takeover(&engine, json!({"pipeline":"usb_mjpeg"}), rear).await;
    applied(&engine, json!({"pipeline":"usb_mjpeg","input_id":"rear"})).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_the_pipeline_while_queued_keeps_the_backup_in_mjpeg() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = dual_format(BOTH);
    let (engine, rear) = pair(&fixture, &front);
    let choice = json!({"pipeline":"libuvch264"});
    queue_adaptation(&engine, choice.clone(), rear.clone()).await;
    applied(&engine, choice).await;
    run_pending(&engine).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    restore(&engine, front, rear).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_after_switch_uses_the_mjpeg_backup_not_the_original_h264_mode() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = dual_format(BOTH);
    let (engine, rear) = pair(&fixture, &front);
    let choice = json!({"pipeline":"libuvch264","input_mode":"uvc_h264"});
    takeover(&engine, choice, rear.clone()).await;
    rejoin(&engine, front, rear).await;
    switch(&engine, "rear").await;
    for delta in [json!({"framerate":30}), json!({"resolution":"1280x720"})] {
        applied(&engine, delta).await;
        check_output(&engine, "rear", HD, "1280x720").await;
        assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    }
    switch(&engine, "front").await;
    applied(&engine, json!({"framerate":30})).await;
    check_output(&engine, "front", FULL, "1280x720").await;
    assert_eq!(pad(&engine, "front").unwrap().0, AVC);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_h264_after_adaptation_does_not_force_it_on_the_mjpeg_backup() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = dual_format(BOTH);
    let (engine, rear) = pair(&fixture, &front);
    let choice = json!({"pipeline":"libuvch264","input_mode":"uvc_h264"});
    takeover(&engine, choice, rear.clone()).await;
    applied(&engine, json!({"pipeline":"libuvch264","framerate":30})).await;
    check_output(&engine, "rear", HD, "1280x720").await;
    assert_eq!(pad(&engine, "rear").unwrap().0, JPEG);
    restore(&engine, front, rear).await;
    assert_eq!(pad(&engine, "front").unwrap().0, AVC);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_refused_rate_and_format_keeps_the_default_size_off_the_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    OWN.set(&[HD]).unwrap();
    ODD.set((1920, 1080, 25)).unwrap();
    recordings();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", &[HD]));
    let engine = Arc::new(engine);
    for delta in [
        json!({"input_mode":"uvc_h264"}),
        json!({"framerate":25,"input_mode":"uvc_h264"}),
    ] {
        let choice = json!({
            "pipeline":"v4l_mjpeg","resolution":null,"picture_shape":null,
            "framerate":30,"video_passthrough":"off"
        });
        launch_as(&engine, choice).await;
        check_default_start(&engine, "front", HD).await;
        let good = engine.known_good_confirmed().unwrap();
        assert_eq!(good.input_id.as_deref(), Some("front"));
        assert_eq!(good.resolution, None);
        assert_eq!(good.framerate, Some(30.0));
        let stream = engine.inner.lock().current_stream().unwrap();

        let change = serde_json::from_value(delta.clone()).unwrap();
        let result = engine.change_config(change).await.unwrap();
        assert_eq!(
            result.phase,
            ConfigChangePhase::Reverted,
            "{delta}: {result:?}"
        );
        {
            let inner = engine.inner.lock();
            assert_eq!(inner.current_stream(), Some(stream));
            assert_eq!(inner.session.as_ref().unwrap().active, "front", "{delta}");
        }
        check_default_start(&engine, "front", HD).await;
        assert_eq!(engine.known_good_confirmed(), Some(good));
        engine.stop(None).await.unwrap();
    }
}

async fn undo_after_default_switch(delta: serde_json::Value) {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (mut engine, _, _) = front_alone_offers_25(&fixture);
    let path = fixture.root().join("capture-geometry.json");
    let preview = &mut Arc::get_mut(&mut engine).unwrap().preview_leg;
    Arc::get_mut(preview)
        .unwrap()
        .use_geometry_file(path.clone());
    let saved =
        || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
    let choice = json!({"pipeline":"usb_mjpeg","picture_shape":null,"resolution":null});
    launch_as(&engine, choice).await;
    check_default_start(&engine, "front", FULL).await;
    let mut good = engine.known_good_confirmed().unwrap();
    assert_eq!(good.input_id.as_deref(), Some("front"));
    assert_eq!(good.resolution, None);
    assert_eq!(good.framerate, Some(30.0));
    let original = json!({"resolution":null,"framerate":30.0});
    assert_eq!(saved(), original);
    let stream = engine.inner.lock().current_stream().unwrap();
    switch(&engine, "rear").await;
    check_default_start(&engine, "rear", HD).await;

    let change = serde_json::from_value(delta).unwrap();
    let result = engine.change_config(change).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    {
        let inner = engine.inner.lock();
        assert_eq!(inner.current_stream().as_ref(), Some(&stream));
        assert_eq!(inner.session.as_ref().unwrap().active, "rear");
    }
    check_default_start(&engine, "rear", HD).await;
    good.input_id = Some("rear".into());
    assert_eq!(engine.known_good_confirmed(), Some(good));
    assert_eq!(saved(), original);

    applied(&engine, json!({"framerate":25})).await;
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    check_jpeg(&engine, "rear", HD, "1920x1080", 25).await;
    assert_eq!(saved(), json!({"resolution":null,"framerate":25.0}));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_switch_restores_the_default_program_on_the_new_camera() {
    undo_after_default_switch(json!({"framerate":25,"input_mode":"uvc_h264"})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_with_the_repeated_switched_id_restores_the_default_program() {
    undo_after_default_switch(json!({"framerate":25,"input_mode":"uvc_h264","input_id":"rear"}))
        .await;
}
