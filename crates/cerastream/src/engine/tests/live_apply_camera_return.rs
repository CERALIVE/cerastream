//! A camera driven through libuvc leaves discovery while it streams, and discovery
//! lists it again only about half a second after it closes. An Apply rebuilds the
//! stream at once, and so does its rollback: both looked for the camera in that gap,
//! found none, and the stream ended. Here the camera is never listed again before
//! the Apply is over, so nothing in these tests waits for it.

use super::*;
use cerastream_core::graph::ElementSpec;
use cerastream_ipc::events::TransitionKind;
use cerastream_ipc::messages::{
    ChangeConfigResult, ConfigChangePhase, InputMode, SwitchInputParams,
};

use crate::engine::capture::realize_capture_leg;
use crate::engine::capture_rebind::bus_error::name_capture_leg_elements;
use crate::engine::capture_resilience::recovery_lanes::REPROMOTE_DWELL_MS;
use crate::engine::change_policy::REASON_NO_CAMERA;
use crate::engine::devices::capture_video_devices;
use crate::engine::mic_routes::tests::Fixture;
use crate::engine::STANDBY_LEG_ID;

/// The legs built so far, as discovery IDs.
type Opened = Arc<parking_lot::Mutex<Vec<String>>>;

/// A USB camera that sends H.264, as discovery lists it.
fn camera(id: &str) -> DiscoveredDevice {
    let entries = if id == "small" {
        [(852, 480), (1280, 720)]
    } else {
        [(1280, 720), (1920, 1080)]
    }
    .map(|(width, height)| {
        CapsEntry::new("video/x-h264")
            .dims(width, height)
            .framerate("30/1")
    })
    .to_vec();
    DiscoveredDevice::video(id, id)
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries)
}

/// An engine streaming from `picked`, or from the first of `cameras`. Each leg takes
/// its camera out of discovery as it opens, and `refused` names the legs, counted
/// from the first, whose camera sends nothing.
async fn streaming(
    fixture: &Fixture,
    cameras: &[&str],
    picked: Option<&str>,
    refused: &'static [usize],
) -> (Engine, Opened) {
    streaming_with_error(fixture, cameras, picked, refused, None).await
}

async fn streaming_with_error(
    fixture: &Fixture,
    cameras: &[&str],
    picked: Option<&str>,
    refused: &'static [usize],
    build_error: Option<usize>,
) -> (Engine, Opened) {
    let full = Some("1920x1080");
    start_streaming(fixture, cameras, picked, refused, build_error, None, full).await
}

async fn streaming_with_shape(
    fixture: &Fixture,
    cameras: &[&str],
    picked: Option<&str>,
    refused: &'static [usize],
    shape: Option<&str>,
    resolution: Option<&str>,
) -> (Engine, Opened) {
    start_streaming(fixture, cameras, picked, refused, None, shape, resolution).await
}

async fn start_streaming(
    fixture: &Fixture,
    cameras: &[&str],
    picked: Option<&str>,
    refused: &'static [usize],
    build_error: Option<usize>,
    shape: Option<&str>,
    resolution: Option<&str>,
) -> (Engine, Opened) {
    gst::init().unwrap();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() =
        registry_with_devices(cameras.iter().map(|id| camera(id)).collect());
    let opened = Opened::default();
    engine.set_test_leg_realizer(Arc::new({
        let (opened, registry) = (Arc::clone(&opened), engine.device_registry());
        move |pipeline, switch, id, index| {
            let leg = {
                let mut opened = opened.lock();
                opened.push(id.to_string());
                opened.len() - 1
            };
            {
                let mut registry = registry.lock().unwrap();
                let now = Instant::now();
                registry.observe_removed(id, now);
                registry.flush(now);
            }
            if build_error == Some(leg) {
                return Err(EngineError::Internal("candidate build failed".into()));
            }
            if refused.contains(&leg) {
                return Ok(None);
            }
            playable(pipeline, switch, id, index)
        }
    }));
    let mut start: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline": "libuvch264",
        "codec": "h264",
        "resolution": resolution,"picture_shape":shape,
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 3000, "balancer": "fixed"},
        "audio": {"mode": "none"}
    }))
    .unwrap();
    start.input_id = picked.map(str::to_owned);
    let reply = engine
        .start(start.clone())
        .await
        .expect("the stream starts");
    assert!(
        capture_video_devices(&engine.device_registry_guard()).is_empty(),
        "every open camera left discovery"
    );
    start.locked_size = reply.locked_size;
    engine.force_known_good(start);
    (engine, opened)
}

async fn apply_720p(engine: &Engine) -> ChangeConfigResult {
    engine
        .change_config(
            serde_json::from_value(serde_json::json!({"resolution": "1280x720"})).unwrap(),
        )
        .await
        .expect("the Apply runs")
}

/// What is on air: the input, its size, and every camera the stream can switch to.
fn on_air(engine: &Engine) -> Option<(String, String, Vec<String>)> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref()?;
    let encode = session.active_encode();
    let cameras = session.legs.iter().filter(|leg| leg.is_capture);
    Some((
        encode.active_input?,
        encode.resolution,
        cameras.map(|leg| leg.id.clone()).collect(),
    ))
}

fn air(input: &str, size: &str, cameras: &[&str]) -> Option<(String, String, Vec<String>)> {
    let cameras = cameras.iter().map(|id| (*id).to_string()).collect();
    Some((input.into(), size.into(), cameras))
}

fn waiting_for_rear(engine: &Engine) {
    let inner = engine.inner.lock();
    assert_eq!(inner.state, StreamState::Streaming);
    let session = inner.session.as_ref().unwrap();
    assert_eq!(session.degraded_inputs, ["rear"]);
    let ctx = session.rebind.as_ref().unwrap();
    assert_eq!(ctx.operator_active.as_ref().unwrap().id, "rear");
    assert!(session.gate_sample().satisfied());
}

/// `id`'s leg reports its camera unplugged, as its source element would.
fn unplug(engine: &Engine, id: &str) {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    let source = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        legs.iter().find(|leg| leg.id == id).unwrap().elements[0].clone()
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "unplugged");
}

fn rediscover_rear(engine: &Engine) {
    *engine.device_registry_guard() = registry_with_devices(vec![camera("rear")]);
    engine.capture_rebind_tick();
}

/// The live session's rejoin clock, for a test to move past the promotion dwell.
fn test_clock(engine: &Engine) -> Arc<parking_lot::Mutex<Instant>> {
    let clock = Arc::new(parking_lot::Mutex::new(Instant::now()));
    let read = Arc::clone(&clock);
    let mut inner = engine.inner.lock();
    let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
    ctx.test_clock = Some(Arc::new(move || *read.lock()));
    clock
}

/// `rear` is listed again and rejoins; behind a backup it waits the dwell.
fn return_rear(engine: &Engine, size: &str, backup: bool) {
    let clock = test_clock(engine);
    rediscover_rear(engine);
    if backup {
        assert_eq!(on_air(engine), air("front", size, &["front", "rear"]));
        *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
        engine.capture_rebind_tick();
    }
    let cameras: &[&str] = if backup {
        &["front", "rear"]
    } else {
        &["rear"]
    };
    assert_eq!(on_air(engine), air("rear", size, cameras));
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert!(session.degraded_inputs.is_empty());
    assert!(session.standby_since.is_none());
}

/// The reviewer's probe: the pick sends nothing through the Apply while another camera
/// plays. The change goes on air on that backup, never the test picture, and the pick
/// takes the program back once it returns and holds for the dwell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dark_pick_during_apply_uses_backup_until_stable_return() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["front", "rear"], Some("rear"), &[3, 5]).await;
    let applied = apply_720p(&engine).await;
    assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
    assert_eq!(applied.state, StreamState::Streaming);
    assert_eq!(*opened.lock(), ["front", "rear", "front", "rear"]);
    assert_eq!(on_air(&engine), air("front", "1280x720", &["front"]));
    waiting_for_rear(&engine);
    return_rear(&engine, "1280x720", true);
    engine.stop(None).await.unwrap();
}

/// The probe's control: the only camera sends nothing through the Apply and its
/// rollback. Black proves nothing about the new settings, so the change is refused;
/// the proven settings stand by on black, never ending the stream, until the camera
/// returns to them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lone_dark_camera_reverts_the_apply_onto_black_standby() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["rear"], Some("rear"), &[1, 2]).await;
    let result = apply_720p(&engine).await;
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert_eq!(result.reason.as_deref(), Some(REASON_NO_CAMERA));
    assert_eq!(
        *opened.lock(),
        ["rear", "rear", "rear"],
        "the Start, the Apply, then its rollback"
    );
    assert_eq!(on_air(&engine), air(STANDBY_LEG_ID, "1920x1080", &[]));
    waiting_for_rear(&engine);
    return_rear(&engine, "1920x1080", false);
    engine.stop(None).await.unwrap();
}

/// A camera the change newly picks is held to the fresh Start's rule: unavailable, the
/// change is refused and the stream it replaced comes back, never another camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newly_picked_dark_camera_is_refused_by_the_apply() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["front", "rear"], Some("front"), &[3]).await;
    let change = serde_json::json!({"input_id": "rear", "resolution": "1280x720"});
    let result = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .expect("the Apply runs");
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(
        on_air(&engine),
        air("front", "1920x1080", &["front", "rear"])
    );
    assert_eq!(
        *opened.lock(),
        ["front", "rear", "front", "rear", "front", "rear"],
        "the Start, the Apply, then its rollback"
    );
    engine.stop(None).await.unwrap();
}

/// After a switch away from it, the silent camera the last proven settings were on is a
/// new pick again: the change is refused and the camera on air stays, as for any new
/// pick. Only the rollback, and the same camera renumbered, count the proven camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn re_picking_a_silent_proven_camera_after_a_switch_is_refused() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["front", "rear"], Some("rear"), &[3, 5]).await;
    let front = SwitchInputParams {
        input_id: "front".into(),
        mode: InputMode::Manual,
    };
    engine.switch_input(front).await.expect("the switch");
    let change = serde_json::json!({"input_id": "rear", "resolution": "1280x720"});
    let result = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .expect("the Apply runs");
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    assert_eq!(
        *opened.lock(),
        ["front", "rear", "front", "rear", "front", "rear"],
        "the Start, the Apply, then its rollback"
    );
    engine.stop(None).await.unwrap();
}

/// The operator's switch to `id`, as CeraUI's Switch button sends it.
async fn switch_to(engine: &Engine, id: &str) {
    let switch = SwitchInputParams {
        input_id: id.into(),
        mode: InputMode::Manual,
    };
    engine.switch_input(switch).await.expect("the switch");
}

/// The operator's pick: the intent, then the live session's camera to promote.
fn picks(engine: &Engine) -> (Option<String>, Option<String>) {
    let inner = engine.inner.lock();
    let intended = inner.intent.intended.as_ref();
    let ctx = inner.session.as_ref().and_then(|s| s.rebind.as_ref());
    (
        intended.and_then(|params| params.input_id.clone()),
        ctx.and_then(|ctx| ctx.operator_active.as_ref().map(|a| a.id.clone())),
    )
}

/// After a live switch to `front`, a change that is refused or fails goes back to
/// `front`, the camera on air before it, and the operator's pick stays `front`. The
/// settings were proven on `rear`; the switch moved the program, not them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_or_failed_change_after_a_switch_keeps_the_switched_camera() {
    // The Apply opens front 3, rear 4 and side 5, in that order: a new pick that sends
    // nothing, then a change that keeps the pick and fails to build it.
    let cases: [(serde_json::Value, &'static [usize], Option<usize>); 2] = [
        (
            serde_json::json!({"input_id": "side", "resolution": "1280x720"}),
            &[5],
            None,
        ),
        (serde_json::json!({"resolution": "1280x720"}), &[], Some(3)),
    ];
    for (change, refused, failed) in cases {
        let fixture = Fixture::new();
        let cameras = ["front", "rear", "side"];
        let (engine, _) =
            streaming_with_error(&fixture, &cameras, Some("rear"), refused, failed).await;
        switch_to(&engine, "front").await;
        assert_eq!(on_air(&engine), air("front", "1920x1080", &cameras));
        let result = engine
            .change_config(serde_json::from_value(change).unwrap())
            .await
            .expect("the Apply runs");
        assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
        assert_eq!(on_air(&engine), air("front", "1920x1080", &cameras));
        let front = Some("front".to_string());
        assert_eq!(picks(&engine), (front.clone(), front));
        engine.stop(None).await.unwrap();
    }
}

/// Re-picking the silent `rear` after switching to `front` is refused, and `front`
/// stays the operator's pick: `rear` rejoins as a backup when it comes back, and
/// `front` is still on air after the dwell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_re_pick_leaves_the_returning_camera_a_backup() {
    let fixture = Fixture::new();
    let (engine, _) = streaming(&fixture, &["front", "rear"], Some("rear"), &[3, 5]).await;
    switch_to(&engine, "front").await;
    let result = engine
        .change_config(
            serde_json::from_value(serde_json::json!({
                "input_id": "rear",
                "resolution": "1280x720"
            }))
            .unwrap(),
        )
        .await
        .expect("the Apply runs");
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    let front = Some("front".to_string());
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    assert_eq!(picks(&engine), (front.clone(), front.clone()));
    let clock = test_clock(&engine);
    rediscover_rear(&engine);
    assert_eq!(
        on_air(&engine),
        air("front", "1920x1080", &["front", "rear"])
    );
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    assert_eq!(
        on_air(&engine),
        air("front", "1920x1080", &["front", "rear"])
    );
    assert_eq!(picks(&engine), (front.clone(), front));
    engine.stop(None).await.unwrap();
}

/// The test pattern is a picture the operator asked for, not a lost camera: a change to
/// it applies though no camera plays afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_to_the_test_pattern_is_not_a_lost_camera() {
    let fixture = Fixture::new();
    let (engine, _) = streaming(&fixture, &["rear"], Some("rear"), &[]).await;
    let result = engine
        .change_config(
            serde_json::from_value(
                serde_json::json!({"pipeline": "test", "input_id": null, "input_mode": null}),
            )
            .unwrap(),
        )
        .await
        .expect("the Apply runs");
    let state = engine.inner.lock().state;
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(
        (result.phase, result.reason, state),
        (ConfigChangePhase::Applied, None, StreamState::Streaming)
    );
}

/// The pick is open through libuvc, so the backup got its number when it was plugged in
/// again, and it keeps that node while it streams. A change, and its rollback, keep the
/// backup on air, and discovery's old row of the pick is not taken for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_keeps_a_backup_on_air_that_has_the_picks_number() {
    fn plugged(serial: &str, node: &str, media: &str) -> DiscoveredDevice {
        let entries = [(1280, 720), (1920, 1080)]
            .map(|(width, height)| CapsEntry::new(media).dims(width, height).framerate("30/1"));
        let mut camera = DiscoveredDevice::video(node, node)
            .with_caps(CapsSummary::from_entries(&entries))
            .with_caps_entries(entries.to_vec());
        camera.serial = Some(serial.into());
        camera.hardware_serial = Some(serial.into());
        camera.platform_hints.vendor_id = Some("2ca3".into());
        camera.platform_hints.product_id = Some("0023".into());
        camera
    }
    let front = |node| plugged("FRONT", node, "video/x-h264");
    let rear = |node| plugged("REAR", node, "image/jpeg");
    for fails in [false, true] {
        gst::init().unwrap();
        let fixture = Fixture::new();
        let mut engine = fixture.routed_engine(AudioBackend::Alsa);
        fixture.set_transport(&mut engine, Arc::new(StubTransport));
        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        engine.set_test_leg_realizer(Arc::new({
            let fail_next = Arc::clone(&fail_next);
            move |pipeline, switch, id, index| {
                if id == "rear" && fail_next.swap(false, Ordering::SeqCst) {
                    return Err(EngineError::Internal("candidate build failed".into()));
                }
                playable(pipeline, switch, id, index)
            }
        }));
        let discovery_lists = |rows| *engine.device_registry_guard() = registry_with_devices(rows);
        discovery_lists(vec![front("front"), rear("rear")]);
        let start: StartParams = serde_json::from_value(serde_json::json!({
            "pipeline": "auto", "input_id": "front", "codec": "h264", "resolution": "1920x1080",
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 3000, "balancer": "fixed"},
            "audio": {"mode": "none"}
        }))
        .unwrap();
        engine
            .start(start.clone())
            .await
            .expect("the stream starts");
        engine.force_known_good(start);
        discovery_lists(vec![]);
        engine.capture_rebind_tick();
        assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
        discovery_lists(vec![rear("front")]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while on_air(&engine) != air("front", "1920x1080", &["front", "rear"]) {
            assert!(Instant::now() < deadline, "the backup stays away");
            engine.capture_rebind_tick();
        }
        switch_to(&engine, "rear").await;

        discovery_lists(vec![rear("front"), front("rear")]);
        fail_next.store(fails, Ordering::SeqCst);
        let result = apply_720p(&engine).await;
        let (phase, size) = if fails {
            (ConfigChangePhase::Reverted, "1920x1080")
        } else {
            (ConfigChangePhase::Applied, "1280x720")
        };
        assert_eq!(result.phase, phase, "{result:?}");
        for rows in [vec![rear("front"), front("rear")], vec![rear("front")]] {
            discovery_lists(rows);
            engine.capture_rebind_tick();
            assert_eq!(on_air(&engine), air("rear", size, &["front", "rear"]));
        }
        {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert!(session.degraded_inputs.is_empty());
            let ctx = session.rebind.as_ref().unwrap();
            assert_eq!(
                ctx.identities["rear"].as_deref(),
                Some("usb:2ca3:0023:REAR")
            );
            assert_eq!(ctx.known["rear"].path.as_deref(), Some("front"));
        }
        discovery_lists(vec![rear("front"), front("rear")]);
        let mut on_rear = engine.inner.lock().current_params.clone().unwrap();
        on_rear.input_id = Some("rear".into());
        let identity = engine.capture_input_identity(&on_rear).unwrap();
        assert_eq!(identity.serial.as_deref(), Some("REAR"));
        engine.stop(None).await.unwrap();
    }
}

/// A failed Apply's rollback meets the dark pick: the proven settings go on air on
/// the backup, and the pick waits to rejoin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dark_pick_during_rollback_keeps_the_proven_settings_on_air() {
    let fixture = Fixture::new();
    let (engine, _) =
        streaming_with_error(&fixture, &["front", "rear"], Some("rear"), &[5], Some(3)).await;
    let result = apply_720p(&engine).await;
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    waiting_for_rear(&engine);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_apply_keeps_the_cameras_discovery_has_not_listed_again() {
    for (picked, camera) in [(Some("rear"), "rear"), (None, "front")] {
        let fixture = Fixture::new();
        let (engine, opened) = streaming(&fixture, &["front", "rear"], picked, &[]).await;
        let applied = apply_720p(&engine).await;
        let live = on_air(&engine);
        let state = engine.inner.lock().state;
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
        assert_eq!(state, StreamState::Streaming);
        assert_eq!(live, air(camera, "1280x720", &["front", "rear"]));
        assert_eq!(
            *opened.lock(),
            ["front", "rear", "front", "rear"],
            "the Start, then the Apply: each opens every camera once"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_live_apply_restores_a_camera_discovery_has_not_listed_again() {
    let fixture = Fixture::new();
    // The Start's leg, then the Apply's: the camera sends nothing in the new mode.
    let (engine, opened) = streaming(&fixture, &["rear"], Some("rear"), &[1]).await;
    let refused = apply_720p(&engine).await;
    let live = on_air(&engine);
    let state = engine.inner.lock().state;
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(refused.phase, ConfigChangePhase::Reverted, "{refused:?}");
    assert_eq!(state, StreamState::Streaming);
    assert_eq!(live, air("rear", "1920x1080", &["rear"]));
    assert_eq!(
        *opened.lock(),
        ["rear", "rear", "rear"],
        "the Start, the Apply, then its rollback"
    );
}

/// The engine rebuilds a live stream on its own too, at a backup camera's frame rate
/// for one, and looks its cameras up just as soon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_rebuild_keeps_the_cameras_discovery_has_not_listed_again() {
    let fixture = Fixture::new();
    let (engine, _) = streaming(&fixture, &["front", "rear"], Some("rear"), &[]).await;
    let engine = Arc::new(engine);
    rebuild(&engine).await;
    let live = on_air(&engine);
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(live, air("rear", "1920x1080", &["front", "rear"]));
}

/// A refused Apply never runs the rebuild gate. Prove the existing graph is
/// still producing and sending on standby, not just before the unplug.
async fn await_standby_output(engine: &Engine) {
    let (sink, before) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (session.program_sink.clone(), session.gate_sample())
    };
    let sample = || engine.inner.lock().session.as_ref().unwrap().gate_sample();
    let pad = sink.static_pad("sink").unwrap();
    let output = Arc::new(Notify::new());
    let wake = Arc::clone(&output);
    let buffers = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    let probe = pad
        .add_probe(buffers, move |_, _| {
            wake.notify_one();
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let bound = engine.change_deadlines.lock().gate();
    let progress = tokio::time::timeout(bound, async {
        loop {
            output.notified().await;
            let now = sample();
            if now.satisfied()
                && now.frames > before.frames
                && now.egress_frames > before.egress_frames
            {
                break;
            }
        }
    })
    .await;
    pad.remove_probe(probe);
    assert!(
        progress.is_ok(),
        "standby stalled: {before:?} -> {:?}",
        sample()
    );
}

/// With its only camera unplugged the program is black, so an Apply is refused before
/// anything restarts. The pick still waits, never opened while gone, and goes back on
/// air at the settings it had once plugged in again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplugged_pick_stays_rejoinable_across_an_apply() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["rear"], Some("rear"), &[]).await;
    unplug(&engine, "rear");
    assert_eq!(on_air(&engine), air(STANDBY_LEG_ID, "1920x1080", &[]));
    let resize = serde_json::json!({"resolution": "1280x720"});
    let refused = engine
        .change_config(serde_json::from_value(resize).unwrap())
        .await;
    assert!(
        matches!(&refused, Err(EngineError::ParamsInvalid(reason))
            if reason == "no camera is available; try again when video returns"),
        "{refused:?}"
    );
    assert_eq!(on_air(&engine), air(STANDBY_LEG_ID, "1920x1080", &[]));
    assert_eq!(*opened.lock(), ["rear"], "never open an unplugged camera");
    await_standby_output(&engine).await;
    waiting_for_rear(&engine);
    return_rear(&engine, "1920x1080", false);
    engine.stop(None).await.unwrap();
}

/// A camera unplugged before a change that picks another one is carried too: it waits,
/// unopened, and rejoins as a backup instead of being lost until the stream restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplugged_camera_stays_rejoinable_when_a_change_picks_another() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["front", "rear"], Some("rear"), &[]).await;
    unplug(&engine, "rear");
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    let change = serde_json::json!({"input_id": "front", "resolution": "1280x720"});
    let applied = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .expect("the Apply runs");
    assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
    assert_eq!(on_air(&engine), air("front", "1280x720", &["front"]));
    assert_eq!(
        *opened.lock(),
        ["front", "rear", "front"],
        "never open an unplugged camera"
    );
    let waiting = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .degraded_inputs
        .clone();
    assert_eq!(waiting, ["rear"]);
    rediscover_rear(&engine);
    assert_eq!(
        on_air(&engine),
        air("front", "1280x720", &["front", "rear"])
    );
    engine.stop(None).await.unwrap();
}

/// The engine's own rebuild carries an unplugged pick the same way, behind the backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplugged_pick_stays_rejoinable_across_an_automatic_rebuild() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["front", "rear"], Some("rear"), &[]).await;
    unplug(&engine, "rear");
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    let engine = Arc::new(engine);
    rebuild(&engine).await;
    assert_eq!(on_air(&engine), air("front", "1920x1080", &["front"]));
    assert_eq!(
        *opened.lock(),
        ["front", "rear", "front"],
        "never open an unplugged camera"
    );
    waiting_for_rear(&engine);
    return_rear(&engine, "1920x1080", true);
    engine.stop(None).await.unwrap();
}

/// The cameras are put back for that change only: once the stream is over, a camera
/// is here only if discovery says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_after_an_apply_asks_discovery_alone() {
    let fixture = Fixture::new();
    let (engine, opened) = streaming(&fixture, &["rear"], Some("rear"), &[]).await;
    let applied = apply_720p(&engine).await;
    assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
    let start = engine.inner.lock().current_params.clone().unwrap();
    engine.stop(None).await.expect("the stream stops");
    opened.lock().clear();
    let refused = engine.start(start).await;
    assert!(
        matches!(&refused, Err(EngineError::CaptureUnavailable { capture_causes, .. })
            if capture_causes.is_empty()),
        "no camera was there to try: {refused:?}"
    );
    assert!(opened.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_source_apply_keeps_only_explicit_shape_locks() {
    for (shape, expected) in [(None, "1280x720"), (Some("widescreen"), "1920x1080")] {
        let fixture = Fixture::new();
        let (engine, _) = streaming_with_shape(
            &fixture,
            &["front", "small"],
            Some("front"),
            &[],
            shape,
            None,
        )
        .await;
        let before = on_air(&engine).unwrap();
        let result = engine
            .change_config(serde_json::from_value(serde_json::json!({"input_id":"small"})).unwrap())
            .await
            .unwrap();
        let after = on_air(&engine).unwrap();
        let current = engine.inner.lock().current_params.clone().unwrap();
        engine.stop(None).await.unwrap();
        assert_eq!(before.1, "1920x1080");
        assert_eq!(result.phase, ConfigChangePhase::Applied);
        assert_eq!(after.0, "small");
        assert_eq!(after.1, expected);
        assert_eq!(current.resolution, None);
        assert_eq!(result.locked_size.as_deref(), shape.map(|_| "1920x1080"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_rollback_restores_the_previous_vertical_size() {
    let fixture = Fixture::new();
    let (engine, _) = streaming_with_shape(
        &fixture,
        &["front"],
        Some("front"),
        &[1],
        Some("vertical"),
        None,
    )
    .await;
    let before = on_air(&engine).unwrap();
    let result = apply_720p(&engine).await;
    let after = on_air(&engine).unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(before.1, "1080x1920");
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    assert_eq!(result.locked_size.as_deref(), Some("1080x1920"));
    assert_eq!(after.1, "1080x1920");
}

pub(super) async fn rebuild(engine: &Arc<Engine>) {
    {
        let mut inner = engine.inner.lock();
        let params = inner.current_params.clone().unwrap();
        Engine::request_internal_transition(&mut inner, TransitionKind::Adapt, params);
    }
    run_pending(engine).await;
}

pub(super) async fn run_pending(engine: &Arc<Engine>) {
    let (ended, end) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel();
    *engine.recovery_clear_barrier.lock() = Some((ended, held));
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    tokio::time::timeout(Duration::from_secs(20), end)
        .await
        .expect("the rebuild ends")
        .unwrap();
    resume.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_internal_rebuild_preserves_vertical_output() {
    let fixture = Fixture::new();
    let (engine, _) =
        streaming_with_shape(&fixture, &["front"], None, &[], Some("vertical"), None).await;
    let engine = Arc::new(engine);
    let before = on_air(&engine).unwrap();
    rebuild(&engine).await;
    let after = on_air(&engine).unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(before.1, "1080x1920");
    assert_eq!(after.1, "1080x1920");
}

fn playable(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    id: &str,
    index: usize,
) -> Result<Option<crate::engine::capture::RealizedCaptureLeg>, EngineError> {
    let mut spec = GraphSpec::new();
    for element in [
        ElementSpec::new("videotestsrc").prop("is-live", "true"),
        ElementSpec::new("videoconvert"),
        ElementSpec::new("videoscale"),
        ElementSpec::new("videorate"),
        ElementSpec::new("queue"),
    ] {
        let at = spec.push(element);
        if at > 0 {
            spec.link(at - 1, at);
        }
    }
    name_capture_leg_elements(&mut spec, id);
    realize_capture_leg(pipeline, switch, &spec, index).map(Some)
}

#[path = "adapted_output.rs"]
mod adapted_output;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn match_feed_on_a_held_backup_reads_its_frame_before_scaling() {
    gst::init().unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    *engine.device_registry_guard() = registry_with_devices(vec![camera("front"), camera("rear")]);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        let mut spec = GraphSpec::new();
        let raw = if id == "rear" {
            "video/x-raw,width=320,height=240,pixel-aspect-ratio=1/1"
        } else {
            "video/x-raw,width=320,height=180,pixel-aspect-ratio=1/1"
        };
        for element in [
            ElementSpec::new("videotestsrc").prop("is-live", "true"),
            ElementSpec::caps(raw),
            ElementSpec::new("videoconvert"),
            ElementSpec::new("videoscale"),
            ElementSpec::new("videorate"),
            ElementSpec::new("queue"),
        ] {
            let at = spec.push(element);
            if at > 0 {
                spec.link(at - 1, at);
            }
        }
        name_capture_leg_elements(&mut spec, id);
        realize_capture_leg(pipeline, switch, &spec, index).map(Some)
    }));
    let mut params = race_start_params();
    params.pipeline = "libuvch264".into();
    params.input_id = Some("front".into());
    params.picture_shape = Some(cerastream_ipc::messages::PictureShape::Widescreen);
    engine.start(params).await.unwrap();
    let apply = |delta| engine.change_config(serde_json::from_value(delta).unwrap());
    let result = apply(serde_json::json!({"picture_shape":"match-feed","input_id":"rear"}))
        .await
        .unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(
        on_air(&engine),
        air("rear", "1440x1080", &["front", "rear"])
    );
    let moved = apply(serde_json::json!({"input_id":"front"}))
        .await
        .unwrap();
    let live = on_air(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(moved.locked_size.as_deref(), Some("1440x1080"));
    assert_eq!(live, air("front", "1440x1080", &["front", "rear"]));
}
