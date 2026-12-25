//! A USB camera that has none of the sizes a stream can be set to, as one with only 4:3
//! sizes. No orientation is saved. Read what its source sends, not what the settings say.
use super::*;

fn rig(fixture: &Fixture, sizes: &'static [(u32, u32)]) -> Arc<Engine> {
    OWN.set(sizes).unwrap();
    // The requested sizes link as on a real source. The camera itself refuses them.
    record_sizes(&[sizes, &[(1920, 1080), (1280, 720), (852, 480)]].concat());
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", sizes));
    Arc::new(engine)
}

async fn start_at(engine: &Arc<Engine>, resolution: &str, choice: serde_json::Value) {
    let mut start = json!({"pipeline":"v4l_mjpeg","picture_shape":null,"resolution":resolution});
    start
        .as_object_mut()
        .unwrap()
        .extend(choice.as_object().unwrap().clone());
    launch_as(engine, start).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_starts_at_one_of_them() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, &[(1440, 1080), (960, 720)]);
    for (resolution, choice, size, output) in [
        ("1920x1080", json!({}), (1440, 1080), "1920x1080"),
        ("1280x720", json!({}), (960, 720), "1280x720"),
        // Without a pick, the first camera is the chosen one.
        (
            "1280x720",
            json!({"pipeline":"auto","input_id":null}),
            (960, 720),
            "1280x720",
        ),
        (
            "1920x1080",
            json!({"picture_shape":"match-feed"}),
            (1440, 1080),
            "1440x1080",
        ),
        // Smaller than every size it has: the picture is scaled down.
        ("852x480", json!({}), (960, 720), "852x480"),
    ] {
        eprintln!("own size: {resolution} {choice}");
        start_at(&engine, resolution, choice).await;
        check_output(&engine, "front", size, output).await;
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_follows_a_change_and_a_replug() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, &[(1440, 1080), (960, 720)]);
    start_at(&engine, "1920x1080", json!({})).await;
    for (resolution, size) in [("1280x720", (960, 720)), ("1920x1080", (1440, 1080))] {
        let result = engine
            .change_config(serde_json::from_value(json!({"resolution":resolution})).unwrap())
            .await
            .unwrap();
        assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
        check_output(&engine, "front", size, resolution).await;
    }
    *engine.device_registry_guard() = registry_with_devices(vec![]);
    engine.capture_rebind_tick();
    assert!(matrix::pad(&engine, "front").is_none());
    *engine.device_registry_guard() =
        registry_with(device("front", "serial-A", OWN.get().unwrap()));
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while matrix::pad(&engine, "front").is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the camera came back");
    check_output(&engine, "front", (1440, 1080), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

/// A picked camera with only 4:3 sizes streams at 1080p and is unplugged. The backup beside it, with
/// only the size `rear`, is on air.
async fn lost_beside(
    fixture: &Fixture,
    rear: (u32, u32),
    policy: &str,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    REAR.set(rear).unwrap();
    let engine = rig(fixture, &[(1440, 1080), (960, 720)]);
    let front = device("front", "serial-A", OWN.get().unwrap());
    let rear = device("rear", "serial-B", &[rear]);
    let both = vec![front, rear.clone()];
    *engine.device_registry_guard() = registry_with_devices(both.clone());
    start_at(&engine, "1920x1080", json!({"failover_rate_policy":policy})).await;
    check_output(&engine, "front", (1440, 1080), "1920x1080").await;
    *engine.device_registry_guard() = registry_with_devices(vec![rear]);
    engine.capture_rebind_tick();
    assert_eq!(engine.inner.lock().session.as_ref().unwrap().active, "rear");
    (engine, both)
}

/// The size the picked camera is open at once it is plugged in again.
async fn plugged_in_again(engine: &Arc<Engine>, cameras: Vec<DiscoveredDevice>) -> (i32, i32) {
    *engine.device_registry_guard() = registry_with_devices(cameras);
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, w, h, _)) = matrix::pad(engine, "front") {
                return (w, h);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picked camera is open again")
}

/// The stream adapted to the smaller backup. The picked camera counts as a backup there, so it opens
/// at a size of its own, also if that is larger than the stream. Then the stream goes back to it.
async fn returns_after_adapting(rear: (u32, u32), adapted: &str) {
    let fixture = Fixture::new();
    let (engine, both) = lost_beside(&fixture, rear, "adapt").await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(6));
    super::super::super::live_apply_camera_return::run_pending(&engine).await;
    check_output(&engine, "rear", rear, adapted).await;

    assert_eq!(plugged_in_again(&engine, both).await, (960, 720));
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    super::super::super::live_apply_camera_return::run_pending(&engine).await;
    check_output(&engine, "front", (1440, 1080), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_returns_to_a_stream_adapted_to_720p() {
    if isolated() {
        returns_after_adapting((1280, 720), "1280x720").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_returns_to_a_stream_adapted_to_480p() {
    if isolated() {
        returns_after_adapting((852, 480), "852x480").await;
    }
}

/// Status shows the size a camera is open at. Only a backup is reported as smaller than what is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_with_only_a_small_size_is_not_reported_as_rescaled() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, &[(640, 480)]);
    start_at(&engine, "1920x1080", json!({})).await;
    check_output(&engine, "front", (640, 480), "1920x1080").await;
    let source = {
        let inner = engine.inner.lock();
        inner.session.as_ref().unwrap().active_source_mode()
    };
    let source = source.expect("status shows the camera's own mode");
    let shown = (source.width, source.height, source.retimed, source.rescaled);
    assert_eq!(shown, (640, 480, false, false));
    engine.stop(None).await.unwrap();
}

/// The small backup is on air, and a change sets another size. The picked camera lists none of these,
/// but it opens at every one. So the change is applied, and that camera is back afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_is_applied_while_a_camera_with_only_four_by_three_sizes_is_away() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = lost_beside(&fixture, (852, 480), "retime").await;
    let change = json!({"resolution":"1280x720"});
    let result = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    check_output(&engine, "rear", (852, 480), "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (960, 720));
    engine.stop(None).await.unwrap();
}

/// One of its sizes can be set, so asking for another is a mistake that must show.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_one_standard_size_is_still_refused_at_another() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = rig(&fixture, &[(1440, 1080), (1280, 720)]);
    let refused = engine
        .start(
            serde_json::from_value(json!({
                "pipeline":"v4l_mjpeg","input_id":"front","resolution":"1920x1080","framerate":30,
                "video_passthrough":"off","audio":{"mode":"none"},
                "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
                "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
            }))
            .unwrap(),
        )
        .await;
    assert!(
        matches!(refused, Err(EngineError::CaptureUnavailable { .. })),
        "{refused:?}"
    );
    start_at(&engine, "1280x720", json!({})).await;
    check_output(&engine, "front", (1280, 720), "1280x720").await;
    engine.stop(None).await.unwrap();
}

/// The size goes by the format the camera is opened in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_in_h264_keeps_1080p_in_mjpeg() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let engine = family::rig(&fixture, [(1440, 1080), (960, 720)]);
    for (choice, media, size) in [
        (json!({"pipeline":"auto"}), "video/x-h264", (1440, 1080)),
        (
            json!({"pipeline":"auto","input_mode":"mjpeg"}),
            "image/jpeg",
            (1920, 1080),
        ),
    ] {
        start_at(&engine, "1920x1080", choice).await;
        let (opened, w, h, _) = matrix::pad(&engine, "front").unwrap();
        assert_eq!((opened.as_str(), w, h), (media, size.0, size.1));
        engine.stop(None).await.unwrap();
    }
}

/// Starts a camera with `odd` only at a frame rate that cannot be set, and `size` at 30 fps.
async fn starts_beside(odd: (u32, u32, u32), size: &'static [(u32, u32)], resolution: &str) {
    ODD.set(odd).unwrap();
    let fixture = Fixture::new();
    let engine = rig(&fixture, size);
    let camera = device("front", "serial-A", size);
    let mut modes = camera.caps_entries.clone();
    let slow = CapsEntry::new("image/jpeg").dims(odd.0, odd.1);
    modes.push(slow.framerate(&format!("{}/1", odd.2)));
    *engine.device_registry_guard() = registry_with(camera.with_caps_entries(modes));
    start_at(&engine, resolution, json!({})).await;
    check_output(&engine, "front", size[0], resolution).await;
    engine.stop(None).await.unwrap();
}

/// The encoder dialog offers this camera 480p, because 15 fps cannot be set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_1080p_only_at_15_fps_starts_at_its_480_lines() {
    if isolated() {
        starts_beside((1920, 1080, 15), &[(640, 480)], "852x480").await;
    }
}

/// The encoder dialog offers this camera 1080p, because 24 fps cannot be set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_720p_only_at_24_fps_starts_at_its_1200_lines() {
    if isolated() {
        starts_beside((1280, 720, 24), &[(1600, 1200)], "1920x1080").await;
    }
}
