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
    *engine.device_registry_guard() = registry_with_devices(vec![rear, front]);
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pad(engine, "front").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picked camera reopened");
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    run_pending(engine).await;
    check_output(engine, "front", FULL, "1920x1080").await;
}
