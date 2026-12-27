//! A USB camera that has none of the sizes a stream can be set to, as one with only 4:3
//! sizes, or only sizes larger than its backup's. Read what its source sends, not what the
//! settings say.
use super::*;
use crate::engine::composition_suspend::{suspend_to_secondary_projection, RESUME_STABLE_DWELL_MS};
use cerastream_ipc::events::TransitionKind;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};

#[path = "camera_sequences.rs"]
mod camera_sequences;
#[path = "layout_choice.rs"]
mod layout_choice;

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

const FOUR_BY_THREE: &[(u32, u32)] = &[(1440, 1080), (960, 720)];

/// A picked camera with the sizes `front` streams at 1080p, or at the resolution in `choice`. The
/// backup beside it has only the size `rear`.
async fn streams_beside(
    fixture: &Fixture,
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    choice: serde_json::Value,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    REAR.set(rear).unwrap();
    let engine = rig(fixture, front);
    let front = device("front", "serial-A", OWN.get().unwrap());
    let rear = device("rear", "serial-B", &[rear]);
    let both = vec![front, rear];
    *engine.device_registry_guard() = registry_with_devices(both.clone());
    let output = choice["resolution"].as_str().unwrap_or("1920x1080");
    start_at(&engine, output, choice.clone()).await;
    check_output(&engine, "front", OWN.get().unwrap()[0], output).await;
    (engine, both)
}

fn active(engine: &Engine) -> String {
    engine.inner.lock().session.as_ref().unwrap().active.clone()
}

/// The stream of [`streams_beside`] once the picked camera is unplugged. The backup is on air.
async fn lost_beside(
    fixture: &Fixture,
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    choice: serde_json::Value,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let (engine, both) = streams_beside(fixture, front, rear, choice).await;
    *engine.device_registry_guard() = registry_with_devices(vec![both[1].clone()]);
    engine.capture_rebind_tick();
    assert_eq!(active(&engine), "rear");
    (engine, both)
}

/// The size the first one of `cameras` is open at once it is plugged in again.
async fn plugged_in_again(engine: &Arc<Engine>, cameras: Vec<DiscoveredDevice>) -> (i32, i32) {
    let id = cameras[0].id.clone();
    *engine.device_registry_guard() = registry_with_devices(cameras);
    engine.settled_rebind_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, w, h, _)) = matrix::pad(engine, &id) {
                return (w, h);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picked camera is open again")
}

/// The backup has only a mode that is larger or faster than the 720p stream with 30 fps. It works, so
/// it takes over, scaled or slowed down. The picked camera then comes back as always.
async fn stands_in(rear: (u32, u32), rate: u32) {
    REAR_RATE.set(rate).unwrap();
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720"});
    let (engine, both) = lost_beside(&fixture, &[(1280, 720)], rear, choice).await;
    check_output(&engine, "rear", rear, "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_with_only_1080p_stands_in_for_a_720p_camera() {
    if isolated() {
        stands_in((1920, 1080), 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_with_only_60_fps_stands_in_for_a_camera_with_30() {
    if isolated() {
        stands_in((1280, 720), 60).await;
    }
}

/// The stream of [`lost_beside`] adapted to the smaller backup.
async fn adapted_beside(
    fixture: &Fixture,
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    choice: serde_json::Value,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let (engine, both) = lost_beside(fixture, front, rear, choice).await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(6));
    super::super::super::live_apply_camera_return::run_pending(&engine).await;
    check_output(&engine, "rear", rear, &format!("{}x{}", rear.0, rear.1)).await;
    (engine, both)
}

/// The picked camera has been open again for long enough, and the stream goes back to it.
async fn goes_back(engine: &Arc<Engine>) {
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    super::super::super::live_apply_camera_return::run_pending(engine).await;
    check_output(engine, "front", OWN.get().unwrap()[0], "1920x1080").await;
}

/// The stream adapted to the smaller backup. The picked camera is opened at `opened` there, also if
/// that is larger than the stream. Then the stream goes back to it.
async fn returns_after_adapting(
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    opened: (i32, i32),
    choice: serde_json::Value,
) {
    let fixture = Fixture::new();
    let (engine, both) = adapted_beside(&fixture, front, rear, choice).await;
    assert_eq!(plugged_in_again(&engine, both).await, opened);
    goes_back(&engine).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_returns_to_a_stream_adapted_to_720p() {
    if isolated() {
        returns_after_adapting(FOUR_BY_THREE, (1280, 720), (960, 720), json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_returns_to_a_stream_adapted_to_480p() {
    if isolated() {
        returns_after_adapting(FOUR_BY_THREE, (852, 480), (960, 720), json!({})).await;
    }
}

const ONLY_1080P: &[(u32, u32)] = &[(1920, 1080)];

/// The picked camera has no size as small as the backup's. It is opened at the size it streams at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_1080p_returns_to_a_stream_adapted_to_720p() {
    if isolated() {
        returns_after_adapting(ONLY_1080P, (1280, 720), (1920, 1080), json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_1080p_and_a_saved_orientation_returns_to_an_adapted_stream() {
    if isolated() {
        let saved = json!({"source_orientation":"landscape"});
        returns_after_adapting(ONLY_1080P, (1280, 720), (1920, 1080), saved).await;
    }
}

/// The picked camera has only 30 fps, and the backup only 25.
async fn returns_beside_a_slower_backup(front: &'static [(u32, u32)], rear: (u32, u32)) {
    REAR_RATE.set(25).unwrap();
    let (w, h) = front[0];
    let opened = (w.try_into().unwrap(), h.try_into().unwrap());
    returns_after_adapting(front, rear, opened, json!({})).await;
}

/// It is opened at a rate it has, which is faster than the stream's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_four_by_three_sizes_returns_beside_a_slower_backup() {
    if isolated() {
        returns_beside_a_slower_backup(FOUR_BY_THREE, (1280, 720)).await;
    }
}

/// It also has a slower rate than the stream's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_a_large_four_by_three_size_and_a_slower_rate_returns() {
    if isolated() {
        ODD.set((1440, 1080, 20)).unwrap();
        returns_beside_a_slower_backup(&[(1440, 1080)], (852, 480)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_1080p_returns_beside_a_slower_backup() {
    if isolated() {
        returns_beside_a_slower_backup(ONLY_1080P, (1920, 1080)).await;
    }
}

/// A camera that has a size as small as the backup's is still opened at that one first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_1080p_and_720p_returns_at_the_size_of_the_adapted_stream() {
    if isolated() {
        let both = &[(1920, 1080), (1280, 720)];
        returns_after_adapting(both, (1280, 720), (1280, 720), json!({})).await;
    }
}

/// The picked camera is open again, and a change is applied before the stream goes back to it. The
/// backup stays on air, and the picked camera is opened once more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_only_1080p_returns_after_a_change_of_the_adapted_stream() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    let change = json!({"pipeline":"auto"});
    let result = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    goes_back(&engine).await;
    engine.stop(None).await.unwrap();
}

/// While the picked camera is away, the operator sets a `change` that only the backup can play. Once
/// the camera is back it is open again, so it can stand in. But the stream does not try to go back
/// to it: each try would fail and interrupt the stream.
async fn stays_on_the_backup(
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    change: serde_json::Value,
) {
    let fixture = Fixture::new();
    let (engine, both) = adapted_beside(&fixture, front, rear, json!({})).await;
    let result = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    plugged_in_again(&engine, both).await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    assert!(engine.inner.lock().intent.pending.is_none());
    check_output(&engine, "rear", rear, &format!("{}x{}", rear.0, rear.1)).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_does_not_try_a_camera_without_the_size_that_is_set() {
    if isolated() {
        let change = json!({"resolution":"1280x720"});
        stays_on_the_backup(ONLY_1080P, (1280, 720), change).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_does_not_try_a_camera_without_the_rate_that_is_set() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        stays_on_the_backup(ONLY_1080P, (1280, 720), json!({"framerate":25})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_does_not_try_a_four_by_three_camera_without_the_rate_that_is_set() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        stays_on_the_backup(FOUR_BY_THREE, (1280, 720), json!({"framerate":25})).await;
    }
}

/// The stream adapted to the smaller or slower backup `rear`, and the picked camera is open beside it
/// again as `id`. The operator changed `before` while it was away.
async fn back_beside(
    fixture: &Fixture,
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    before: Option<serde_json::Value>,
    id: &str,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let (engine, mut both) = adapted_beside(fixture, front, rear, json!({})).await;
    if let Some(delta) = before {
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    }
    both[0] = device(id, "serial-A", front);
    plugged_in_again(&engine, both.clone()).await;
    check_output(&engine, "rear", rear, &format!("{}x{}", rear.0, rear.1)).await;
    (engine, both)
}

fn is_adapted(engine: &Engine) -> bool {
    engine.inner.lock().adapted_backup().is_some()
}

/// The cover keeps playing until the picked camera completes its return dwell.
async fn is_brought_back_by(
    front: &'static [(u32, u32)],
    before: Option<serde_json::Value>,
    id: &str,
    then: serde_json::Value,
    size: (u32, u32),
) {
    let fixture = Fixture::new();
    let (engine, both) = back_beside(&fixture, front, (1280, 720), before, id).await;
    let live = then["resolution"].as_str().unwrap_or("1280x720").to_owned();
    assert_eq!(change(&engine, then).await, ConfigChangePhase::Applied);
    check_jpeg(&engine, "rear", (1280, 720), &live, 30).await;
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    super::super::super::live_apply_camera_return::run_pending(&engine).await;
    let output = format!("{}x{}", size.0, size.1);
    check_output(&engine, id, size, &output).await;
    assert!(!is_adapted(&engine));
    unplugged(&engine, id, &both);
    check_output(&engine, "rear", (1280, 720), &output).await;
    plugged_in_again(&engine, both).await;
    after_a_while(&engine);
    check_output(&engine, id, size, &output).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_is_on_air_once_its_own_size_is_set_again() {
    if isolated() {
        let before = Some(json!({"resolution":"1280x720"}));
        let then = json!({"resolution":"1920x1080"});
        is_brought_back_by(ONLY_1080P, before, "front", then, (1920, 1080)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renumbered_camera_is_on_air_once_its_own_size_is_set_again() {
    if isolated() {
        let before = Some(json!({"resolution":"1280x720"}));
        let then = json!({"resolution":"1920x1080"});
        is_brought_back_by(ONLY_1080P, before, "front-2", then, (1920, 1080)).await;
    }
}

/// The stream still has the size of the picked camera, not the one of the backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_is_on_air_once_its_own_rate_is_set_again() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        let before = Some(json!({"framerate":25}));
        let then = json!({"framerate":30});
        is_brought_back_by(ONLY_1080P, before, "front", then, (1920, 1080)).await;
    }
}

/// Nothing was changed before. The stream would go back to the picked camera anyway, a bit later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_is_on_air_once_another_size_of_its_own_is_set() {
    if isolated() {
        let front = &[(1920, 1080), (852, 480)];
        let then = json!({"resolution":"852x480"});
        is_brought_back_by(front, None, "front", then, (852, 480)).await;
    }
}

/// Without a pick, the first camera is the chosen one. It is on air again, and still not picked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_camera_is_on_air_once_its_own_size_is_set_again() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"input_id":null});
    let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
    for size in ["1280x720", "1920x1080"] {
        let phase = change(&engine, json!({"resolution":size})).await;
        assert_eq!(phase, ConfigChangePhase::Applied, "{size}");
        if size == "1280x720" {
            plugged_in_again(&engine, both.clone()).await;
            // Discovery lists the one that was plugged in last behind the other one.
            let listed = both.iter().rev().cloned().collect();
            *engine.device_registry_guard() = registry_with_devices(listed);
        }
    }
    check_jpeg(&engine, "rear", (1280, 720), "1920x1080", 30).await;
    goes_back(&engine).await;
    let intended = engine.inner.lock().intent.intended.clone();
    assert_eq!(intended.unwrap().input_id, None);
    engine.stop(None).await.unwrap();
}

/// The picked camera lists what is set, but refuses it. Then the backup covers for it as in any change,
/// and the stream goes back to the picked camera once that works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_covers_if_the_picked_camera_refuses_its_own_size() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = back_beside(&fixture, ONLY_1080P, (1280, 720), None, "front").await;
    check_cover(&engine).await;
    *matrix::FAIL_NEXT.lock() = Some("front".into());
    let phase = change(&engine, json!({"resolution":"1920x1080"})).await;
    assert_eq!(phase, ConfigChangePhase::Applied);
    assert!(matrix::FAIL_NEXT.lock().is_none());
    check_jpeg(&engine, "rear", (1280, 720), "1920x1080", 30).await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    check_open_front(&engine);
    assert_eq!(active(&engine), "rear", "before adapted restore");
    assert!(is_adapted(&engine));
    goes_back(&engine).await;
    check_jpeg(&engine, "front", (1920, 1080), "1920x1080", 30).await;
    assert!(!is_adapted(&engine));
    engine.stop(None).await.unwrap();
}

async fn applied_on_backup(
    engine: &Arc<Engine>,
    delta: serde_json::Value,
    output: &str,
    rate: i32,
) {
    assert!(is_adapted(engine));
    assert_eq!(change(engine, delta).await, ConfigChangePhase::Applied);
    check_jpeg(engine, "rear", (1280, 720), output, rate).await;
}

fn check_pick(engine: &Engine, id: &str) {
    let inner = engine.inner.lock();
    let intended = inner.intent.intended.as_ref().unwrap();
    assert_eq!(intended.input_id.as_deref(), Some(id));
    assert_eq!(inner.cameras().pick().unwrap().id(), id);
}

async fn check_cover(engine: &Engine) {
    check_jpeg(engine, "rear", (1280, 720), "1280x720", 30).await;
    check_open_front(engine);
}

fn check_open_front(engine: &Engine) {
    assert_eq!(
        matrix::pad(engine, "front"),
        Some(("image/jpeg".into(), 1920, 1080, gst::Fraction::new(30, 1)))
    );
    check_pick(engine, "front");
}

fn check_named_after_dwell(engine: &Engine, id: &str) {
    after_a_while(engine);
    assert_eq!(active(engine), id);
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(30));
    assert!(engine.inner.lock().intent.pending.is_none());
    assert!(!is_adapted(engine));
    check_pick(engine, id);
}

/// The operator names the backup, so the change is not for the picked camera that has the size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_the_named_backup_lacks_is_applied_beside_the_picked_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = back_beside(&fixture, ONLY_1080P, (1280, 720), None, "front").await;
    check_cover(&engine).await;
    let delta = json!({"input_id":"rear","resolution":"1920x1080"});
    applied_on_backup(&engine, delta, "1920x1080", 30).await;
    check_pick(&engine, "rear");
    assert!(!is_adapted(&engine));
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    assert_eq!(active(&engine), "rear");
    check_named_after_dwell(&engine, "rear");
    check_jpeg(&engine, "rear", (1280, 720), "1920x1080", 30).await;
    engine.stop(None).await.unwrap();
}

/// The same resize without a name leaves the return to front outstanding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resizing_the_adapted_backup_without_a_pick_returns_to_front_after_dwell() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = back_beside(&fixture, ONLY_1080P, (1280, 720), None, "front").await;
    check_cover(&engine).await;
    let delta = json!({"resolution":"1920x1080"});
    applied_on_backup(&engine, delta, "1920x1080", 30).await;
    check_pick(&engine, "front");
    assert!(is_adapted(&engine));
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    assert_eq!(active(&engine), "rear");
    goes_back(&engine).await;
    assert!(!is_adapted(&engine));
    check_pick(&engine, "front");
    check_jpeg(&engine, "front", (1920, 1080), "1920x1080", 30).await;
    engine.stop(None).await.unwrap();
}

/// Both cameras have only 30 fps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_neither_camera_has_is_applied_in_an_adapted_stream() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = back_beside(&fixture, ONLY_1080P, (1280, 720), None, "front").await;
    applied_on_backup(&engine, json!({"framerate":25}), "1280x720", 25).await;
    engine.stop(None).await.unwrap();
}

/// The picked camera has the size, but is still away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_only_a_lost_picked_camera_has_is_applied() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
    let delta = json!({"resolution":"1920x1080"});
    applied_on_backup(&engine, delta, "1920x1080", 30).await;
    engine.stop(None).await.unwrap();
}

/// The backup is unplugged, so the picked camera is on air alone, still in the mode of the backup. Its own
/// size can be set there as well, and the stream then goes back to it as always.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_alone_in_an_adapted_stream_can_have_its_own_size_again() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let before = Some(json!({"resolution":"1280x720"}));
    let (engine, both) = back_beside(&fixture, ONLY_1080P, (1280, 720), before, "front").await;
    unplugged(&engine, "rear", &both);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;
    let phase = change(&engine, json!({"resolution":"1920x1080"})).await;
    assert_eq!(phase, ConfigChangePhase::Applied);
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    goes_back(&engine).await;
    assert!(!is_adapted(&engine));
    engine.stop(None).await.unwrap();
}

/// The backup has the size that is set, or neither camera has it. Then the backup stays on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_stays_on_air_through_a_change_that_is_not_for_the_picked_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let front = &[(1920, 1080), (1280, 720)];
    let (engine, _) = back_beside(&fixture, front, (1280, 720), None, "front").await;
    for size in ["852x480", "1280x720"] {
        let changed = change(&engine, json!({"resolution":size})).await;
        assert_eq!(changed, ConfigChangePhase::Applied, "{size}");
        check_jpeg(&engine, "rear", (1280, 720), size, 30).await;
        assert!(is_adapted(&engine));
    }
    engine.stop(None).await.unwrap();
}

async fn change(engine: &Arc<Engine>, delta: serde_json::Value) -> ConfigChangePhase {
    let delta = serde_json::from_value(delta).unwrap();
    engine.change_config(delta).await.unwrap().phase
}

/// An edit alone never cuts to the backup. Lose front to exercise the subsequent cover and return.
async fn set_for_the_backup(
    fixture: &Fixture,
    rear: (u32, u32),
    delta: serde_json::Value,
    is_away: bool,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = if is_away {
        lost_beside(fixture, ONLY_1080P, rear, choice).await
    } else {
        streams_beside(fixture, ONLY_1080P, rear, choice).await
    };
    let output = delta["resolution"]
        .as_str()
        .unwrap_or("1920x1080")
        .to_owned();
    let rate = delta["framerate"]
        .as_i64()
        .unwrap_or(30)
        .try_into()
        .unwrap();
    let serving = if is_away { "rear" } else { "front" };
    assert_eq!(active(&engine), serving, "before output Apply");
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    assert_eq!(active(&engine), serving, "immediately after output Apply");
    if !is_away {
        check_jpeg(&engine, "front", (1920, 1080), &output, rate).await;
        unplugged(&engine, "front", &both);
    }
    assert_eq!(active(&engine), "rear", "front absent before first rebind");
    check_jpeg(&engine, "rear", rear, &output, rate).await;
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    (engine, both)
}

/// The cameras have been open for so long that the stream goes back to the one it waits for.
pub(super) fn after_a_while(engine: &Engine) {
    let mut inner = engine.inner.lock();
    let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
    let due = ctx.now() + Duration::from_secs(30);
    ctx.test_clock = Some(Arc::new(move || due));
    drop(inner);
    engine.capture_rebind_tick();
}

fn unplugged(engine: &Engine, id: &str, both: &[DiscoveredDevice]) {
    let left = both.iter().filter(|camera| camera.id != id).cloned();
    *engine.device_registry_guard() = registry_with_devices(left.collect());
    engine.capture_rebind_tick();
}

/// The backup stays on air for as long as it works. Once it is unplugged the picked camera takes over at
/// once, and keeps the picture when the backup is back.
async fn covers_for_the_backup(rear: (u32, u32), delta: serde_json::Value, is_away: bool) {
    let fixture = Fixture::new();
    let output = delta["resolution"]
        .as_str()
        .unwrap_or("1920x1080")
        .to_owned();
    let (engine, both) = set_for_the_backup(&fixture, rear, delta, is_away).await;
    assert_eq!(active(&engine), "rear", "after first front rebind");
    after_a_while(&engine);
    assert_eq!(active(&engine), "rear", "after first front dwell");
    check_output(&engine, "rear", rear, &output).await;
    // The same after the picked camera was unplugged once more.
    unplugged(&engine, "front", &both);
    assert_eq!(active(&engine), "rear", "after second front loss");
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    assert_eq!(active(&engine), "rear", "after second front rebind");
    after_a_while(&engine);
    assert_eq!(active(&engine), "rear", "after second front dwell");
    check_output(&engine, "rear", rear, &output).await;

    unplugged(&engine, "rear", &both);
    assert_eq!(active(&engine), "front", "immediately after rear loss");
    check_output(&engine, "front", (1920, 1080), &output).await;

    *engine.device_registry_guard() = registry_with_devices(both);
    engine.settled_rebind_tick();
    assert!(matrix::pad(&engine, "rear").is_some());
    assert_eq!(active(&engine), "front", "after rear rebind");
    after_a_while(&engine);
    assert_eq!(active(&engine), "front", "after rear dwell");
    check_output(&engine, "front", (1920, 1080), &output).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_size_covers_for_the_backup() {
    if isolated() {
        covers_for_the_backup((1280, 720), json!({"resolution":"1280x720"}), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_that_returns_without_the_set_size_covers_for_the_backup() {
    if isolated() {
        covers_for_the_backup((1280, 720), json!({"resolution":"1280x720"}), true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_rate_covers_for_the_backup() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        covers_for_the_backup((1920, 1080), json!({"framerate":25}), false).await;
    }
}

/// The backup has the rate only at a smaller size, but it does have it, so the change is not undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_rate_covers_for_a_smaller_backup() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        covers_for_the_backup((1280, 720), json!({"framerate":25}), false).await;
    }
}

/// The same in a stream that adapted to the backup before the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_covers_for_the_backup_that_a_stream_adapted_to() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
    let delta = json!({"resolution":"1280x720"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    after_a_while(&engine);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    unplugged(&engine, "rear", &both);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;

    *engine.device_registry_guard() = registry_with_devices(both);
    engine.settled_rebind_tick();
    after_a_while(&engine);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;
    engine.stop(None).await.unwrap();
}

/// The picked camera is unplugged, the operator sets 720p, which only the backup has, and the picked
/// one is back as `id`. The backup stays on air also after the change `then`, whatever that is.
async fn stays_on_air_through(id: &str, then: serde_json::Value, phase: ConfigChangePhase) {
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
    let delta = json!({"resolution":"1280x720"});
    assert_eq!(active(&engine), "rear", "before 720p Apply");
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    assert_eq!(active(&engine), "rear", "immediately after 720p Apply");
    both[0] = device(id, "serial-A", ONLY_1080P);
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    let output = then["resolution"].as_str().unwrap_or("1280x720").to_owned();
    let rate = then["framerate"].as_i64().unwrap_or(30).try_into().unwrap();
    assert_eq!(active(&engine), "rear", "after {id} rebind before {then}");
    assert_eq!(change(&engine, then).await, phase);
    assert_eq!(active(&engine), "rear", "immediately after second Apply");
    check_jpeg(&engine, "rear", (1280, 720), &output, rate).await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    assert_eq!(active(&engine), "rear", "after second {id} rebind");
    after_a_while(&engine);
    assert_eq!(active(&engine), "rear", "after {id} dwell");
    check_jpeg(&engine, "rear", (1280, 720), &output, rate).await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_through_another_frame_rate() {
    if isolated() {
        stays_on_air_through(
            "front-2",
            json!({"framerate":25}),
            ConfigChangePhase::Applied,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_when_its_size_is_set_again() {
    if isolated() {
        let same = json!({"resolution":"1280x720"});
        stays_on_air_through("front-2", same, ConfigChangePhase::Applied).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_through_another_encoder() {
    if isolated() {
        stays_on_air_through(
            "front-2",
            json!({"pipeline":"auto"}),
            ConfigChangePhase::Applied,
        )
        .await;
    }
}

/// The same with the number that the settings name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_through_another_encoder_beside_the_named_camera() {
    if isolated() {
        stays_on_air_through(
            "front",
            json!({"pipeline":"auto"}),
            ConfigChangePhase::Applied,
        )
        .await;
    }
}

/// Both are open. Only the operator's Switch puts the backup on air before the second change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_through_another_encoder_beside_an_open_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let delta = json!({"resolution":"1280x720"});
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = streams_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_jpeg(&engine, "front", (1920, 1080), "1280x720", 30).await;
    switch(&engine, "rear").await;
    let encoder = json!({"pipeline":"auto"});
    assert_eq!(change(&engine, encoder).await, ConfigChangePhase::Applied);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    after_a_while(&engine);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    engine.stop(None).await.unwrap();
}

/// The picked camera opens at 1080p then, which is not the size that this change sets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_no_camera_has_is_applied_beside_a_camera_under_another_number() {
    if isolated() {
        let neither = json!({"resolution":"3840x2160"});
        stays_on_air_through("front-2", neither, ConfigChangePhase::Applied).await;
    }
}

/// The picked camera is back under a new number, is unplugged again, and is away while the operator
/// changes something. Once it is back it still only stands in for the backup, which has the size that
/// is set, by the change `before` it came back first or by the one `then`.
async fn stays_on_air_after_a_change_while_away(
    before: Option<serde_json::Value>,
    then: serde_json::Value,
) {
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
    let resized = before.is_some();
    if let Some(delta) = before {
        assert_eq!(active(&engine), "rear", "before first away Apply");
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        assert_eq!(active(&engine), "rear", "after first away Apply");
    }
    both[0] = device("front-2", "serial-A", ONLY_1080P);
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    assert_eq!(active(&engine), "rear", "after front-2 rebind");
    after_a_while(&engine);
    if resized {
        assert_eq!(active(&engine), "rear", "after front-2 dwell at 720p");
    } else {
        eprintln!("after front-2 dwell at original 1080p: {}", active(&engine));
    }
    unplugged(&engine, "front-2", &both);
    assert_eq!(active(&engine), "rear", "before away Apply {then}");
    assert_eq!(change(&engine, then).await, ConfigChangePhase::Applied);
    assert_eq!(active(&engine), "rear", "immediately after away Apply");
    both[0] = device("front-3", "serial-A", ONLY_1080P);
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    assert_eq!(active(&engine), "rear", "after front-3 rebind");
    after_a_while(&engine);
    assert_eq!(active(&engine), "rear", "after front-3 dwell");
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_after_another_change_while_the_picked_camera_is_away() {
    if isolated() {
        let size = json!({"resolution":"1280x720"});
        stays_on_air_after_a_change_while_away(Some(size), json!({"pipeline":"auto"})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_backup_stays_on_air_if_its_size_is_set_while_the_picked_camera_is_away_again() {
    if isolated() {
        stays_on_air_after_a_change_while_away(None, json!({"resolution":"1280x720"})).await;
    }
}

/// The operator switches to the picked camera, although it lacks the size that is set. So the stream goes
/// back to it after an unplug, as to any camera. The same if it was alone on air for a change before the
/// switch, and after a change that follows it.
async fn goes_back_once_switched_to(
    alone_for: Option<serde_json::Value>,
    then: Option<serde_json::Value>,
) {
    let fixture = Fixture::new();
    let delta = json!({"resolution":"1280x720"});
    let (engine, both) = set_for_the_backup(&fixture, (1280, 720), delta, false).await;
    if let Some(delta) = alone_for {
        unplugged(&engine, "rear", &both);
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        *engine.device_registry_guard() = registry_with_devices(both.clone());
        engine.settled_rebind_tick();
        switch(&engine, "rear").await;
    }
    switch(&engine, "front").await;
    if let Some(delta) = then {
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        check_output(&engine, "front", (1920, 1080), "1280x720").await;
    }
    unplugged(&engine, "front", &both);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    after_a_while(&engine);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_camera_without_the_set_size_that_was_switched_to() {
    if isolated() {
        goes_back_once_switched_to(None, None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_camera_without_the_set_size_that_was_alone_and_switched_to() {
    if isolated() {
        goes_back_once_switched_to(Some(json!({"pipeline":"auto"})), None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_camera_without_the_set_size_that_was_switched_to_before_a_change()
{
    if isolated() {
        goes_back_once_switched_to(None, Some(json!({"framerate":25}))).await;
    }
}

/// The operator switches to the second camera, which lacks the size that is set, and then sets that
/// size again. The stream still goes back to that camera after an unplug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_the_second_camera_after_a_switch_and_a_change() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut both) = streams_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
    switch(&engine, "rear").await;
    let delta = json!({"resolution":"1920x1080"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    unplugged(&engine, "rear", &both);
    assert_eq!(active(&engine), "front");
    both.reverse();
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    after_a_while(&engine);
    check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

/// The operator switched to the picked camera, although it lacks the size that is set. It is unplugged,
/// and that size is set again while it is away. The stream still goes back to it once it is plugged in
/// as `back_as`.
async fn goes_back_after_a_change_while_away(back_as: &str) {
    let fixture = Fixture::new();
    let size = json!({"resolution":"1280x720"});
    let (engine, mut both) = set_for_the_backup(&fixture, (1280, 720), size.clone(), false).await;
    switch(&engine, "front").await;
    unplugged(&engine, "front", &both);
    assert_eq!(active(&engine), "rear");
    assert_eq!(change(&engine, size).await, ConfigChangePhase::Applied);
    both[0] = device(back_as, "serial-A", ONLY_1080P);
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    after_a_while(&engine);
    check_output(&engine, back_as, (1920, 1080), "1280x720").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_camera_that_was_switched_to_after_a_change_while_it_is_away() {
    if isolated() {
        goes_back_after_a_change_while_away("front").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_renumbered_camera_after_a_change_while_it_is_away() {
    if isolated() {
        goes_back_after_a_change_while_away("front-2").await;
    }
}

/// Only rear offers 720p. The encoder scales front rather than undoing the switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_change_keeps_the_switched_front_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = streams_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
    switch(&engine, "rear").await;
    switch(&engine, "front").await;
    check_output(&engine, "front", (1920, 1080), "1920x1080").await;
    let delta = json!({"resolution":"1280x720"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_jpeg(&engine, "front", (1920, 1080), "1280x720", 30).await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    after_a_while(&engine);
    check_jpeg(&engine, "front", (1920, 1080), "1280x720", 30).await;
    engine.stop(None).await.unwrap();
}

/// The stream is set to 1080p, which only the first camera has. The operator switches to the second one,
/// with 720p.
async fn switched_to_720p(fixture: &Fixture) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = streams_beside(fixture, ONLY_1080P, (1280, 720), choice).await;
    switch(&engine, "rear").await;
    check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    (engine, both)
}

/// The camera that the operator switched to stays on air through each of the `changes`. None of them
/// sets another size.
async fn keeps_the_one_switched_to(changes: &[serde_json::Value]) {
    let fixture = Fixture::new();
    let (engine, mut both) = switched_to_720p(&fixture).await;
    for delta in changes {
        eprintln!("switched to, then {delta}");
        assert_eq!(
            change(&engine, delta.clone()).await,
            ConfigChangePhase::Applied
        );
        after_a_while(&engine);
        check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    }
    // It is still the one that the stream goes back to.
    unplugged(&engine, "rear", &both);
    both.reverse();
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    after_a_while(&engine);
    check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_camera_switched_to_stays_on_air_through_another_encoder() {
    if isolated() {
        keeps_the_one_switched_to(&[json!({"pipeline":"auto"})]).await;
    }
}

/// The first change takes the preset from the other camera. So the next one asks this camera too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_camera_switched_to_stays_on_air_through_one_change_after_another() {
    if isolated() {
        let same = json!({"resolution":"1920x1080"});
        let encoder = json!({"pipeline":"auto"});
        keeps_the_one_switched_to(&[encoder, same, json!({"framerate":25})]).await;
    }
}

/// The first camera was unplugged and is back beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_camera_switched_to_stays_on_air_beside_the_first_one_that_is_back() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = switched_to_720p(&fixture).await;
    unplugged(&engine, "front", &both);
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    let delta = json!({"pipeline":"auto"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    after_a_while(&engine);
    check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    engine.stop(None).await.unwrap();
}

/// The picked camera covers for the backup, which is back beside it with the size that is set. A change
/// of another setting leaves the picture where it is, as the return of the backup did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_that_covers_stays_on_air_beside_the_backup_that_is_back() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let size = json!({"resolution":"1280x720"});
    let (engine, mut both) = set_for_the_backup(&fixture, (1280, 720), size, false).await;
    unplugged(&engine, "rear", &both);
    both.reverse();
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    after_a_while(&engine);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;
    let delta = json!({"pipeline":"auto"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    after_a_while(&engine);
    check_output(&engine, "front", (1920, 1080), "1280x720").await;
    engine.stop(None).await.unwrap();
}

/// The first camera is gone. A change that is no matter of the size is applied, and costs no picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_camera_switched_to_stays_on_air_alone_through_another_frame_rate() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let (engine, both) = switched_to_720p(&fixture).await;
    unplugged(&engine, "front", &both);
    for delta in [json!({"pipeline":"auto"}), json!({"framerate":25})] {
        eprintln!("switched to, alone, then {delta}");
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        check_output(&engine, "rear", (1280, 720), "1920x1080").await;
    }
    engine.stop(None).await.unwrap();
}

/// The backup is gone, and the picked camera is on air without the size that is set. A change to another
/// setting keeps it there, whether or not it has the requested output size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_that_covers_for_the_backup_stays_on_air_through_changes() {
    use ConfigChangePhase::Applied;
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let delta = json!({"resolution":"1280x720"});
    let (engine, both) = set_for_the_backup(&fixture, (1280, 720), delta, false).await;
    unplugged(&engine, "rear", &both);
    for (delta, phase, output) in [
        (json!({"pipeline":"auto"}), Applied, "1280x720"),
        (json!({"resolution":"852x480"}), Applied, "852x480"),
        (json!({"resolution":"1920x1080"}), Applied, "1920x1080"),
    ] {
        eprintln!("covers through {delta}");
        assert_eq!(change(&engine, delta).await, phase);
        check_jpeg(&engine, "front", (1920, 1080), output, 30).await;
    }
    engine.stop(None).await.unwrap();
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
    let (engine, both) = lost_beside(
        &fixture,
        FOUR_BY_THREE,
        (852, 480),
        json!({"failover_rate_policy":"retime"}),
    )
    .await;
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
    *engine.device_registry_guard() = registry_with(device("front", "serial-A", size));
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

/// The stream of [`lost_beside`] once a layout of both cameras has lost its main one, and the backup
/// streams alone.
async fn suspend_a_layout(engine: &Arc<Engine>) {
    {
        let mut inner = engine.inner.lock();
        let mut layout = inner.intent.intended.clone().unwrap();
        layout.composition = Some(CompositionConfig {
            rect: None,
            secondary_input_id: "rear".into(),
            layout: CompositionLayout::PipTopRight,
            alpha: None,
        });
        let alone = suspend_to_secondary_projection(&layout).unwrap();
        inner.intent.on_operator_start(layout);
        Engine::request_internal_transition(&mut inner, TransitionKind::Suspend, alone);
    }
    super::super::super::live_apply_camera_return::run_pending(engine).await;
    assert_eq!(active(engine), "rear");
}

/// The cameras that are open have been back for so long that a layout can return. The change this asks
/// for, if any.
fn asked_after_a_while(engine: &Engine) -> Option<TransitionKind> {
    let settled = Duration::from_millis(RESUME_STABLE_DWELL_MS);
    let mut inner = engine.inner.lock();
    let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
    for back in ctx.committed_at.values_mut() {
        *back = back.checked_sub(settled).unwrap();
    }
    drop(inner);
    engine.composition_suspend_tick();
    let inner = engine.inner.lock();
    inner.intent.pending.as_ref().map(|own| own.kind)
}

/// Both cameras have the set size. That alone must not turn the secondary into a permanent pick.
async fn layout_after_change(delta: serde_json::Value, phase: ConfigChangePhase) {
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let output = delta["resolution"]
        .as_str()
        .unwrap_or("1280x720")
        .to_owned();
    let rate = delta["framerate"]
        .as_i64()
        .unwrap_or(30)
        .try_into()
        .unwrap();
    assert_eq!(change(&engine, delta).await, phase);
    check_jpeg(&engine, "rear", (1280, 720), &output, rate).await;
    assert_eq!(asked_after_a_while(&engine), None);

    both[0].id = "front-2".into();
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    assert_eq!(active(&engine), "rear");
    {
        let inner = engine.inner.lock();
        let layout = &inner.intent.pending.as_ref().unwrap().projection;
        assert_eq!(layout.input_id.as_deref(), Some("front-2"));
        assert_eq!(
            layout.composition.as_ref().unwrap().secondary_input_id,
            "rear"
        );
        assert_eq!(layout.resolution.as_deref(), Some(output.as_str()));
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_an_encoder_change() {
    if isolated() {
        layout_after_change(json!({"pipeline":"auto"}), ConfigChangePhase::Applied).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_a_rate_change() {
    if isolated() {
        ODD.set((1280, 720, 25)).unwrap();
        REAR_RATE.set(25).unwrap();
        layout_after_change(json!({"framerate":25}), ConfigChangePhase::Applied).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_a_rescaled_size_change() {
    if isolated() {
        layout_after_change(
            json!({"resolution":"3840x2160"}),
            ConfigChangePhase::Applied,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_returns_after_an_undone_format_change() {
    if isolated() {
        layout_after_change(
            json!({"input_mode":"uvc_h264"}),
            ConfigChangePhase::Reverted,
        )
        .await;
    }
}

/// Both cameras drop out. The main one returns first and keeps the resized output through rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_rollback_waits_for_the_secondary_when_the_main_camera_is_on_air() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let (engine, mut both) = lost_beside(&fixture, &[(1280, 720)], (1280, 720), choice).await;
    suspend_a_layout(&engine).await;
    let layout = engine.inner.lock().intent.intended.clone().unwrap();
    engine.force_known_good(layout);
    unplugged(&engine, "rear", &both[1..]);
    assert_eq!(
        plugged_in_again(&engine, both[..1].to_vec()).await,
        (1280, 720)
    );
    check_output(&engine, "front", (1280, 720), "1280x720").await;

    let applied = change(&engine, json!({"pipeline":"auto"})).await;
    assert_eq!(applied, ConfigChangePhase::Applied);
    check_output(&engine, "front", (1280, 720), "1280x720").await;
    let resized = change(&engine, json!({"resolution":"3840x2160"})).await;
    assert_eq!(resized, ConfigChangePhase::Applied);
    check_jpeg(&engine, "front", (1280, 720), "3840x2160", 30).await;
    let undone = change(&engine, json!({"input_mode":"uvc_h264"})).await;
    assert_eq!(undone, ConfigChangePhase::Reverted);
    check_jpeg(&engine, "front", (1280, 720), "3840x2160", 30).await;
    assert_eq!(asked_after_a_while(&engine), None);

    both.swap(0, 1);
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    assert_eq!(active(&engine), "front");
    assert_eq!(asked_after_a_while(&engine), Some(TransitionKind::Resume));
    let pending = engine.inner.lock().intent.pending.clone().unwrap();
    assert_eq!(pending.projection.resolution.as_deref(), Some("3840x2160"));
    engine.stop(None).await.unwrap();
}

/// The main camera of a layout is back as `id`, on a port where it lacks the set size. The layout would
/// be refused with it, and the stream interrupted for each try. So it waits until that camera has the
/// size again.
async fn a_layout_waits_for_the_set_size(id: &str) {
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720"});
    let (engine, both) = lost_beside(&fixture, HD_AND_1080P, (1280, 720), choice).await;
    waits_for_the_set_size(engine, both, id, false).await;
}

const HD_AND_1080P: &[(u32, u32)] = &[(1280, 720), (1920, 1080)];

/// The same, and once the main camera is back without the size a change names it, if `is_named`. Then it is on
/// air alone, and the layout goes on waiting for the size.
async fn waits_for_the_set_size(
    engine: Arc<Engine>,
    mut both: Vec<DiscoveredDevice>,
    id: &str,
    is_named: bool,
) {
    let sizes = HD_AND_1080P;
    suspend_a_layout(&engine).await;

    both[0] = device(id, "serial-A", ONLY_1080P);
    *TOO_FAST.lock() = Some((1280, 720));
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    assert_eq!(asked_after_a_while(&engine), None);
    check_output(&engine, "rear", (1280, 720), "1280x720").await;
    if is_named {
        let delta = json!({"input_id":id});
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        check_output(&engine, id, (1920, 1080), "1280x720").await;
        assert_eq!(asked_after_a_while(&engine), None);
    }

    unplugged(&engine, id, &both);
    *TOO_FAST.lock() = None;
    both[0] = device(id, "serial-A", sizes);
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    let asked = asked_after_a_while(&engine);
    assert_eq!(asked, Some(TransitionKind::Resume));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_the_set_size_of_its_main_camera() {
    if isolated() {
        a_layout_waits_for_the_set_size("front").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_the_set_size_of_a_main_camera_with_another_number() {
    if isolated() {
        a_layout_waits_for_the_set_size("front-2").await;
    }
}

/// The change names the main camera. That does not give the layout what it needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_the_set_size_of_a_main_camera_that_a_change_names() {
    if isolated() {
        let fixture = Fixture::new();
        let choice = json!({"resolution":"1280x720"});
        let (engine, both) = lost_beside(&fixture, HD_AND_1080P, (1280, 720), choice).await;
        waits_for_the_set_size(engine, both, "front", true).await;
    }
}

/// The operator had switched to the main camera before there was a layout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_the_set_size_of_a_main_camera_that_was_switched_to_before() {
    if isolated() {
        let fixture = Fixture::new();
        let choice = json!({"resolution":"1280x720"});
        let (engine, both) = streams_beside(&fixture, HD_AND_1080P, (1280, 720), choice).await;
        switch(&engine, "rear").await;
        switch(&engine, "front").await;
        unplugged(&engine, "front", &both);
        waits_for_the_set_size(engine, both, "front", false).await;
    }
}

/// The same with a change while the main camera is away, and another one once it is back without the size.
/// The backup has yet another size, so the layout goes on waiting for its main camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_the_set_size_through_changes() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720","failover_rate_policy":"retime"});
    let sizes = &[(1280, 720), (1920, 1080)];
    let (engine, mut both) = lost_beside(&fixture, sizes, (852, 480), choice).await;
    suspend_a_layout(&engine).await;
    let encoder = json!({"pipeline":"auto"});
    let applied = ConfigChangePhase::Applied;
    assert_eq!(change(&engine, encoder.clone()).await, applied);

    both[0] = device("front", "serial-A", ONLY_1080P);
    *TOO_FAST.lock() = Some((1280, 720));
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    assert_eq!(asked_after_a_while(&engine), None);
    assert_eq!(change(&engine, encoder).await, applied);
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    assert_eq!(asked_after_a_while(&engine), None);
    check_output(&engine, "rear", (852, 480), "1280x720").await;

    unplugged(&engine, "front", &both);
    *TOO_FAST.lock() = None;
    both[0] = device("front", "serial-A", sizes);
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    let asked = asked_after_a_while(&engine);
    assert_eq!(asked, Some(TransitionKind::Resume));
    engine.stop(None).await.unwrap();
}

/// Both cameras capture at 30. Only the program changes to 25.
async fn a_rate_is_applied(
    front: &'static [(u32, u32)],
    rear: (u32, u32),
    is_away: bool,
    delta: serde_json::Value,
) {
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = if is_away {
        lost_beside(&fixture, front, rear, choice).await
    } else {
        streams_beside(&fixture, front, rear, choice).await
    };
    let output = delta["resolution"]
        .as_str()
        .unwrap_or("1920x1080")
        .to_owned();
    let stream = engine.inner.lock().current_stream();
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    let (on_air, size) = if is_away {
        ("rear", rear)
    } else {
        ("front", front[0])
    };
    check_jpeg(&engine, on_air, size, &output, 25).await;
    if is_away {
        let stream = stream.unwrap();
        assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
        assert_eq!(active(&engine), "rear", "after front rebind");
        after_a_while(&engine);
        check_jpeg(&engine, "rear", rear, &output, 25).await;
        check_open_front(&engine);
        {
            let inner = engine.inner.lock();
            let pick = inner.cameras().pick().unwrap().camera().unwrap();
            assert_eq!(pick.serial.as_deref(), Some("serial-A"));
            assert!(inner.cameras().lost().is_empty());
        }

        // Front lacks 25, but must take over without waiting if rear drops.
        unplugged(&engine, "rear", &both);
        assert_eq!(active(&engine), "front", "immediately after rear loss");
        check_jpeg(&engine, "front", front[0], &output, 25).await;
        let mut returning = both;
        returning.reverse();
        let width = i32::try_from(rear.0).unwrap();
        let height = i32::try_from(rear.1).unwrap();
        assert_eq!(plugged_in_again(&engine, returning).await, (width, height));
        assert_eq!(active(&engine), "front", "after rear rebind");
        after_a_while(&engine);
        check_jpeg(&engine, "front", front[0], &output, 25).await;
        let jpeg = (
            "image/jpeg".to_owned(),
            width,
            height,
            gst::Fraction::new(30, 1),
        );
        assert_eq!(matrix::pad(&engine, "rear"), Some(jpeg));
        assert!(engine.inner.lock().cameras().lost().is_empty());
        assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied() {
    if isolated() {
        a_rate_is_applied(ONLY_1080P, (1920, 1080), false, json!({"framerate":25})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_beside_a_smaller_backup() {
    if isolated() {
        a_rate_is_applied(ONLY_1080P, (1280, 720), false, json!({"framerate":25})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_on_a_camera_with_only_four_by_three_sizes() {
    if isolated() {
        a_rate_is_applied(FOUR_BY_THREE, (1280, 720), false, json!({"framerate":25})).await;
    }
}

/// The backup has the size that is set with it, but not the rate either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_with_a_size() {
    if isolated() {
        let delta = json!({"resolution":"1280x720","framerate":25});
        a_rate_is_applied(ONLY_1080P, (1280, 720), false, delta).await;
    }
}

/// Front can cover at 25 without displacing a working rear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_while_the_picked_one_is_away() {
    if isolated() {
        a_rate_is_applied(ONLY_1080P, (1920, 1080), true, json!({"framerate":25})).await;
    }
}

/// The same with an automatic source, which asks the backup on air for exactly what is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_with_an_automatic_source() {
    if isolated() {
        let delta = json!({"pipeline":"auto","framerate":25});
        a_rate_is_applied(ONLY_1080P, (1280, 720), true, delta).await;
    }
}

/// The same with the picked camera alone on air, in a stream that adapted to a smaller backup which is lost by now.
/// The stream still goes back to the size that is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_no_camera_has_is_applied_with_an_automatic_source_once_a_backup_is_lost() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, both) = back_beside(&fixture, ONLY_1080P, (1280, 720), None, "front").await;
        unplugged(&engine, "rear", &both);
        assert_eq!(active(&engine), "front");
        let delta = json!({"pipeline":"auto","framerate":25});
        assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
        check_jpeg(&engine, "front", (1920, 1080), "1280x720", 25).await;
        goes_back(&engine).await;
        check_jpeg(&engine, "front", (1920, 1080), "1920x1080", 25).await;
        engine.stop(None).await.unwrap();
    }
}

/// Only the picked camera has the rate, and it is away. The change is applied, and the stream goes back to
/// that camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_that_only_a_lost_picked_camera_has_is_applied() {
    if !isolated() {
        return;
    }
    ODD.set((1920, 1080, 25)).unwrap();
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = lost_beside(&fixture, ONLY_1080P, (1920, 1080), choice).await;
    let applied = ConfigChangePhase::Applied;
    assert_eq!(change(&engine, json!({"framerate":25})).await, applied);
    check_output(&engine, "rear", (1920, 1080), "1920x1080").await;
    plugged_in_again(&engine, both).await;
    after_a_while(&engine);
    assert_eq!(active(&engine), "front");
    engine.stop(None).await.unwrap();
}

/// Only the size changes. The backup has it, but not the rate, which the operator did not touch. It works, so
/// it goes on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_a_backup_with_another_rate_has_is_applied() {
    if isolated() {
        REAR_RATE.set(60).unwrap();
        covers_for_the_backup((1280, 720), json!({"resolution":"1280x720"}), false).await;
    }
}

/// Rear offers 50. Front stays on air until explicitly switched, then rear sends 50.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_within_the_range_of_a_backup_is_applied() {
    if !isolated() {
        return;
    }
    REAR_RANGE.set((30, 60)).unwrap();
    REAR_RATE.set(50).unwrap();
    let fixture = Fixture::new();
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, _) = streams_beside(&fixture, ONLY_1080P, (1920, 1080), choice).await;
    let delta = json!({"framerate":50});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_jpeg(&engine, "front", (1920, 1080), "1920x1080", 50).await;
    switch(&engine, "rear").await;
    check_jpeg(&engine, "rear", (1920, 1080), "1920x1080", 50).await;
    engine.stop(None).await.unwrap();
}

/// The stream adapted to a backup with 25 fps, which then drops out as well, and the camera `id` with 30 goes
/// on air. The stream still runs at 25. The operator changes something else than the rate, so that is applied.
async fn another_setting_is_applied_once_a_slower_backup_is_lost(id: &str) {
    REAR_RATE.set(25).unwrap();
    let delta = json!({"picture_shape":"vertical"});
    is_applied_once_a_backup_is_lost(id, (1920, 1080), delta).await;
}

/// The same with the change `delta`, and a backup with the size `rear` that the stream adapted to.
async fn is_applied_once_a_backup_is_lost(id: &str, rear: (u32, u32), delta: serde_json::Value) {
    REAR.set(rear).unwrap();
    let fixture = Fixture::new();
    let engine = rig(&fixture, ONLY_1080P);
    let row = |id: &&str| match *id {
        "front" => device("front", "serial-A", ONLY_1080P),
        "rear" => device("rear", "serial-B", &[rear]),
        _ => device("spare", "serial-C", ONLY_1080P),
    };
    let there = |ids: &[&str]| {
        let rows = ids.iter().map(row).collect();
        *engine.device_registry_guard() = registry_with_devices(rows);
        engine.capture_rebind_tick();
    };
    there(&["front", "rear", "spare"]);
    start_at(&engine, "1920x1080", json!({})).await;
    there(&["front", "rear"]);
    there(&["rear"]);
    assert_eq!(active(&engine), "rear");
    engine.rate_adapt_tick_at(Instant::now() + Duration::from_secs(6));
    super::super::super::live_apply_camera_return::run_pending(&engine).await;
    assert!(is_adapted(&engine));

    let back = ["rear", id].iter().rev().map(row).collect();
    assert_eq!(plugged_in_again(&engine, back).await, (1920, 1080));
    there(&[id]);
    assert_eq!(active(&engine), id);
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    assert_eq!(active(&engine), id);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_setting_is_applied_on_the_picked_camera_once_a_slower_backup_is_lost() {
    if isolated() {
        another_setting_is_applied_once_a_slower_backup_is_lost("front").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_setting_is_applied_on_a_third_camera_once_a_slower_backup_is_lost() {
    if isolated() {
        another_setting_is_applied_once_a_slower_backup_is_lost("spare").await;
    }
}

/// The video source is set to automatic there. Every camera is asked for the mode of the stream anew then, and
/// the one on air lacks it. It is opened as it was.
async fn an_automatic_source_is_applied_once_a_backup_is_lost(id: &str, rear: (u32, u32)) {
    is_applied_once_a_backup_is_lost(id, rear, json!({"pipeline":"auto"})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_is_applied_on_the_picked_camera_once_a_slower_backup_is_lost() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        an_automatic_source_is_applied_once_a_backup_is_lost("front", (1920, 1080)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_is_applied_on_a_third_camera_once_a_slower_backup_is_lost() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        an_automatic_source_is_applied_once_a_backup_is_lost("spare", (1920, 1080)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_is_applied_on_the_picked_camera_once_a_smaller_backup_is_lost() {
    if isolated() {
        an_automatic_source_is_applied_once_a_backup_is_lost("front", (1280, 720)).await;
    }
}

/// The stream is set to 720p, and the backup on air has only 1080p. The change `delta` sets the video source to
/// automatic, and the backup stays on air. Once the first camera is back, `then` is on air.
async fn an_automatic_source_is_applied_on_a_backup(delta: serde_json::Value, then: &str) {
    let fixture = Fixture::new();
    let choice = json!({"resolution":"1280x720"});
    let (engine, both) = lost_beside(&fixture, &[(1280, 720)], (1920, 1080), choice).await;
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_output(&engine, "rear", (1920, 1080), "1280x720").await;
    assert_eq!(plugged_in_again(&engine, both).await, (1280, 720));
    after_a_while(&engine);
    assert_eq!(active(&engine), then);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_is_applied_on_a_backup_without_the_set_size() {
    if isolated() {
        an_automatic_source_is_applied_on_a_backup(json!({"pipeline":"auto"}), "front").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_source_is_applied_on_a_backup_without_the_set_size_that_is_named_with_it() {
    if isolated() {
        let delta = json!({"pipeline":"auto","input_id":"rear"});
        an_automatic_source_is_applied_on_a_backup(delta, "rear").await;
    }
}

/// The picked camera is back as `id`, and the operator names it, with the change `then` or on its own. It is
/// on air at once, also if it lacks the size `output` that is set, and the stream goes back to it after an
/// unplug. The same as after a manual switch.
async fn is_on_air_once_named(
    engine: Arc<Engine>,
    mut both: Vec<DiscoveredDevice>,
    id: &str,
    then: serde_json::Value,
    output: &str,
) {
    both[0] = device(id, "serial-A", ONLY_1080P);
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    names(&engine, &both, then, output).await;
}

/// The change `then` names the first one of the `cameras`.
async fn names(
    engine: &Arc<Engine>,
    cameras: &[DiscoveredDevice],
    mut then: serde_json::Value,
    output: &str,
) {
    let id = cameras[0].id.as_str();
    assert_eq!(active(engine), "rear");
    then["input_id"] = json!(id);
    assert_eq!(change(engine, then).await, ConfigChangePhase::Applied);
    check_output(engine, id, (1920, 1080), output).await;
    assert!(!is_adapted(engine));
    after_a_while(engine);
    check_output(engine, id, (1920, 1080), output).await;

    unplugged(engine, id, cameras);
    assert_eq!(active(engine), "rear");
    assert_eq!(
        plugged_in_again(engine, cameras.to_vec()).await,
        (1920, 1080)
    );
    after_a_while(engine);
    check_output(engine, id, (1920, 1080), output).await;
    engine.stop(None).await.unwrap();
}

/// The picked camera came back after the operator set 720p, which only the backup has.
async fn is_named_without_the_set_size(id: &str, then: serde_json::Value) {
    let fixture = Fixture::new();
    let size = json!({"resolution":"1280x720"});
    let (engine, both) = set_while_away(&fixture, (1280, 720), size).await;
    is_on_air_once_named(engine, both, id, then, "1280x720").await;
}

/// The picked camera is unplugged, and the operator sets a `delta` that only the backup can play.
async fn set_while_away(
    fixture: &Fixture,
    rear: (u32, u32),
    delta: serde_json::Value,
) -> (Arc<Engine>, Vec<DiscoveredDevice>) {
    let choice = json!({"failover_rate_policy":"retime"});
    let (engine, both) = lost_beside(fixture, ONLY_1080P, rear, choice).await;
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    (engine, both)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_size_is_on_air_once_named() {
    if isolated() {
        is_named_without_the_set_size("front", json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renumbered_camera_without_the_set_size_is_on_air_once_named() {
    if isolated() {
        is_named_without_the_set_size("front-2", json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_size_is_on_air_once_named_with_another_encoder() {
    if isolated() {
        is_named_without_the_set_size("front-2", json!({"pipeline":"auto"})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_rate_is_on_air_once_named() {
    if isolated() {
        REAR_RATE.set(25).unwrap();
        let fixture = Fixture::new();
        let rate = json!({"framerate":25});
        let (engine, both) = set_while_away(&fixture, (1920, 1080), rate).await;
        is_on_air_once_named(engine, both, "front", json!({}), "1920x1080").await;
    }
}

/// The size does not cost the operator the camera they name with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_is_named_with_a_size_only_the_backup_has_is_on_air() {
    if isolated() {
        let fixture = Fixture::new();
        let choice = json!({"failover_rate_policy":"retime"});
        let (engine, both) = lost_beside(&fixture, ONLY_1080P, (1280, 720), choice).await;
        let size = json!({"resolution":"1280x720"});
        is_on_air_once_named(engine, both, "front", size, "1280x720").await;
    }
}

/// It is plugged in under a new number, and the change is faster than the stream, which has not opened it yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_is_on_air_once_named_before_it_is_open_again() {
    if isolated() {
        let fixture = Fixture::new();
        let size = json!({"resolution":"1280x720"});
        let (engine, mut both) = set_while_away(&fixture, (1280, 720), size).await;
        both[0] = device("front-2", "serial-A", ONLY_1080P);
        *engine.device_registry_guard() = registry_with_devices(both.clone());
        names(&engine, &both, json!({}), "1280x720").await;
    }
}

/// The stream runs in the size of the backup and keeps it, as with any camera that is named there. The picked
/// one lacks that size, so it is scaled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_size_of_the_backup_is_on_air_once_named() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
        is_on_air_once_named(engine, both, "front", json!({}), "1280x720").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renumbered_camera_without_the_size_of_the_backup_is_on_air_once_named() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
        is_on_air_once_named(
            engine,
            both,
            "front-2",
            json!({"pipeline":"auto"}),
            "1280x720",
        )
        .await;
    }
}

/// The operator set the size of the backup in that stream, so the picked camera has neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picked_camera_without_the_set_size_is_on_air_once_named_in_an_adapted_stream() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, both) = adapted_beside(&fixture, ONLY_1080P, (1280, 720), json!({})).await;
        let size = json!({"resolution":"1280x720"});
        assert_eq!(change(&engine, size).await, ConfigChangePhase::Applied);
        is_on_air_once_named(engine, both, "front", json!({}), "1280x720").await;
    }
}

/// An explicit pick changes the picture even when neither camera has the output size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_no_camera_has_is_applied_with_a_named_camera() {
    if !isolated() {
        return;
    }
    let fixture = Fixture::new();
    let size = json!({"resolution":"1280x720"});
    let (engine, both) = set_while_away(&fixture, (1280, 720), size).await;
    assert_eq!(plugged_in_again(&engine, both.clone()).await, (1920, 1080));
    check_cover(&engine).await;
    let delta = json!({"input_id":"front","resolution":"852x480"});
    assert_eq!(change(&engine, delta).await, ConfigChangePhase::Applied);
    check_pick(&engine, "front");
    check_jpeg(&engine, "front", (1920, 1080), "852x480", 30).await;
    assert_eq!(plugged_in_again(&engine, both).await, (1920, 1080));
    check_named_after_dwell(&engine, "front");
    check_jpeg(&engine, "front", (1920, 1080), "852x480", 30).await;
    engine.stop(None).await.unwrap();
}
