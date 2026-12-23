use super::*;
use crate::engine::held_devices::leg_input_kind;
use cerastream_core::sources::SourceSpec;
use cerastream_ipc::events::CaptureState;

fn strict_engine(fixture: &Fixture, devices: Vec<DiscoveredDevice>) -> (Arc<Engine>, Opened) {
    gst::init().unwrap();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with_devices(devices);
    let attempts = Opened::default();
    let log = attempts.clone();
    engine.test_source_probe = Some(Arc::new(move |build, device| {
        let kind = leg_input_kind(build, device).unwrap();
        if matches!(kind, InputKind::HdmiV4l2 { .. }) {
            return true;
        }
        let source = SourceSpec::build(kind);
        let caps = source
            .elements
            .iter()
            .flat_map(|element| &element.props)
            .find(|(key, _)| key == "caps")
            .expect("compressed source caps")
            .1
            .clone();
        log.lock().push(format!("{}: {caps}", device.id));
        device.caps_entries.iter().any(|row| {
            let (Some(w), Some(h)) = (row.width, row.height) else {
                return false;
            };
            row.framerates.iter().any(|fps| {
                caps == format!("{},width={w},height={h},framerate={fps}", row.media_type)
            })
        })
    }));
    engine.set_test_leg_realizer(Arc::new(playable));
    (Arc::new(engine), attempts)
}

fn request(id: &str, size: &str, fps: f64) -> StartParams {
    serde_json::from_value(serde_json::json!({
        "pipeline":"auto","input_id":id,"resolution":size,"framerate":fps,
        "video_passthrough":"off","failover_rate_policy":"adapt","audio":{"mode":"none"},
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    }))
    .unwrap()
}

fn pocket() -> DiscoveredDevice {
    DiscoveredDevice::video("Pocket", "pocket").with_caps_entries(vec![
        CapsEntry::new("video/x-h264")
            .dims(1920, 1080)
            .framerate("60/1"),
        CapsEntry::new("video/x-h264")
            .dims(1280, 720)
            .framerate("25/1")
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(852, 480)
            .framerate("60000/1001"),
    ])
}

fn encode(engine: &Engine) -> ActiveEncode {
    let inner = engine.inner.lock();
    inner.session.as_ref().unwrap().active_encode()
}

fn sd_camera(id: &str, fps: &str) -> DiscoveredDevice {
    let row = CapsEntry::new("image/jpeg").dims(852, 480).framerate(fps);
    DiscoveredDevice::video(id, id).with_caps_entries(vec![row])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pocket_opens_on_retry_without_changing_hdmi_output() {
    let fixture = Fixture::new();
    let mut hdmi = DiscoveredDevice::video("HDMI", "hdmi").with_caps_entries(vec![CapsEntry::new(
        "video/x-raw",
    )
    .dims(1920, 1080)
    .framerate("60000/1001")]);
    hdmi.platform_hints.driver = Some("hdmirx".into());
    let (engine, attempts) = strict_engine(&fixture, vec![hdmi, pocket()]);
    engine
        .start(request("hdmi", "852x480", 59.94))
        .await
        .unwrap();
    engine.capture_rebind_tick();
    let encode = encode(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(
        *attempts.lock(),
        [
            "pocket: video/x-h264,width=852,height=480,framerate=60000/1001",
            "pocket: video/x-h264,width=1280,height=720,framerate=30/1"
        ]
    );
    assert_eq!(encode.capture.unwrap().state, CaptureState::Normal);
    assert_eq!(encode.active_input.as_deref(), Some("hdmi"));
    assert_eq!(encode.resolution, "852x480");
    assert_eq!(encode.framerate, 59.94);
}

#[test]
fn selected_pocket_still_receives_the_exact_request() {
    let fixture = Fixture::new();
    let (engine, attempts) = strict_engine(&fixture, vec![pocket()]);
    assert!(engine
        .build_session(&request("pocket", "852x480", 59.94))
        .is_err());
    assert_eq!(
        *attempts.lock(),
        ["pocket: video/x-h264,width=852,height=480,framerate=60000/1001"]
    );
}

async fn restore(media: &str, rate_only: bool) {
    let fixture = Fixture::new();
    let front =
        DiscoveredDevice::video("front", "front").with_caps_entries(vec![CapsEntry::new(media)
            .dims(1920, 1080)
            .framerate("30/1")]);
    let backup = if rate_only {
        CapsEntry::new(media).dims(1920, 1080).framerate("25/1")
    } else {
        CapsEntry::new(media).dims(1280, 720).framerate("30/1")
    };
    let rear = DiscoveredDevice::video("rear", "rear").with_caps_entries(vec![backup]);
    let (engine, attempts) = strict_engine(&fixture, vec![front.clone(), rear.clone()]);
    engine
        .start(request("front", "1920x1080", 30.0))
        .await
        .unwrap();
    *engine.device_registry_guard() = registry_with_devices(vec![rear.clone()]);
    unplug(&engine, "front");
    let since = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session.automatic_failover.as_ref().unwrap().since
    };
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(&engine).await;
    let adapted = encode(&engine);
    assert_eq!(adapted.active_input.as_deref(), Some("rear"));
    assert_eq!(
        adapted.resolution,
        if rate_only { "1920x1080" } else { "1280x720" }
    );
    assert_eq!(adapted.framerate, if rate_only { 25.0 } else { 30.0 });

    attempts.lock().clear();
    *engine.device_registry_guard() = registry_with_devices(vec![front, rear]);
    engine.capture_rebind_tick();
    engine.capture_rebind_tick();
    let committed = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session
            .rebind
            .as_ref()
            .unwrap()
            .committed_at
            .get("front")
            .copied()
    };
    let Some(returned) = committed else {
        engine.stop(None).await.unwrap();
        panic!("primary failed to rejoin: {:?}", attempts.lock());
    };
    assert_eq!(
        *attempts.lock(),
        [
            if rate_only {
                format!("front: {media},width=1920,height=1080,framerate=25/1")
            } else {
                format!("front: {media},width=1280,height=720,framerate=30/1")
            },
            format!("front: {media},width=1920,height=1080,framerate=30/1")
        ]
    );
    engine.rate_adapt_tick_at(returned + Duration::from_millis(2999));
    assert!(engine.inner.lock().intent.pending.is_none());
    engine.rate_adapt_tick_at(returned + Duration::from_millis(3000));
    assert_eq!(
        engine.inner.lock().intent.pending.as_ref().unwrap().kind,
        TransitionKind::Restore
    );
    run_pending(&engine).await;
    let restored = encode(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(restored.active_input.as_deref(), Some("front"));
    assert_eq!(restored.resolution, "1920x1080");
    assert_eq!(restored.framerate, 30.0);
    assert!(restored.capture.unwrap().suspension.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h264_1080_only_restores_from_720() {
    restore("video/x-h264", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mjpeg_1080_only_restores_from_720() {
    restore("image/jpeg", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h264_30_only_restores_from_25() {
    restore("video/x-h264", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mjpeg_30_only_restores_from_25() {
    restore("image/jpeg", true).await;
}

#[test]
fn incomplete_spare_still_probes_the_original_request() {
    let listed = CapsEntry::new("video/x-h264")
        .dims(1280, 720)
        .framerate("30/1");
    let mut no_width = listed.clone();
    no_width.width = None;
    let mut no_height = listed.clone();
    no_height.height = None;
    let mut no_rate = listed.clone();
    no_rate.framerates.clear();
    for rows in [
        vec![],
        vec![no_width, listed.clone()],
        vec![no_height, listed],
        vec![no_rate],
        vec![CapsEntry::new("video/x-h264")
            .dims(640, 480)
            .framerate("30/1")],
    ] {
        let fixture = Fixture::new();
        let mut spare = pocket();
        spare.caps_entries = rows;
        let front = sd_camera("front", "25/1");
        let (engine, attempts) = strict_engine(&fixture, vec![front, spare]);
        let session = engine
            .build_session(&request("front", "852x480", 25.0))
            .unwrap();
        assert_eq!(session.degraded_inputs, ["pocket"]);
        assert!(attempts
            .lock()
            .iter()
            .any(|caps| caps == "pocket: video/x-h264,width=852,height=480,framerate=25/1"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn faster_spare_rejoins_after_both_node_moves() {
    let fixture = Fixture::new();
    let front = sd_camera("front", "25/1");
    let spare = |id| {
        let mut camera = sd_camera(id, "30/1");
        camera.platform_hints.vendor_id = Some("0x19f7".into());
        camera.platform_hints.product_id = Some("0x0080".into());
        camera
    };
    let (engine, attempts) = strict_engine(&fixture, vec![front.clone(), spare("one")]);
    engine
        .start(request("front", "852x480", 25.0))
        .await
        .unwrap();
    engine.capture_rebind_tick();
    assert_eq!(on_air(&engine), air("front", "852x480", &["front", "one"]));
    for id in ["two", "one"] {
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone()]);
        engine.capture_rebind_tick();
        *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), spare(id)]);
        engine.capture_rebind_tick();
        assert_eq!(on_air(&engine), air("front", "852x480", &["front"]));
        engine.capture_rebind_tick();
        assert_eq!(
            on_air(&engine),
            air("front", "852x480", &["front", id]),
            "{:?}",
            attempts.lock()
        );
    }
    engine.stop(None).await.unwrap();
}
