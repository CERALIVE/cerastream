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
