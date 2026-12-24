//! The second camera of a live layout is lost while plugged in and returns under another
//! number. Its ID follows the number, so the layout has to follow it: the live one, and the
//! stored ones that a later change, a rollback or the loss of the first camera starts from.

use super::super::camera_identity::{in_own_process, A};
use super::*;
use cerastream_ipc::messages::ConfigChangePhase;

const RENUMBERED: &str = "/dev/video5";

/// A live layout whose second camera A was lost and is back as [`RENUMBERED`].
async fn returned_renumbered(root: &std::path::Path) -> Cameras {
    let cameras = swap_bench(root, Some(BOUND)).await;
    let engine = &cameras.engine;
    let a = engine.device_registry_guard().get(A).unwrap().clone();
    assert_eq!(swap_in(&cameras, A).phase, ConfigChangePhase::Applied);
    let running = engine.inner.lock().current_params.clone().unwrap();
    engine.force_known_good(running);
    let read = cameras.source_of(A);
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(read.upcast_ref()), "read failed");
    // The bench's stand-in for a rejoin carries the first second camera's name. Open A itself.
    REJOIN_SPEC.lock().retain(|(at, _)| at != &cameras.pipeline);
    let renumbered = DiscoveredDevice {
        id: RENUMBERED.into(),
        path: Some(RENUMBERED.into()),
        ..a
    };
    discover(engine, &[&cameras.primary, &cameras.secondary, &renumbered]);
    engine.capture_rebind_tick();
    assert!(cameras.has_leg(RENUMBERED) && !cameras.has_leg(A));
    cameras
}

/// Picking the camera the layout already shows opens nothing, and another one replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renumbered_second_camera_can_still_be_switched() {
    if !in_own_process(
        module_path!(),
        "a_renumbered_second_camera_can_still_be_switched",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = returned_renumbered(root.path()).await;
    let shown = cameras.source_of(RENUMBERED);
    let same = swap_in(&cameras, RENUMBERED);
    assert!(cameras.source_of(RENUMBERED) == shown, "opened again");
    let other = cameras.secondary.id.clone();
    *cameras.engine.layout_test_spec.lock() = Some(named(&other, source()));
    let switched = swap_in(&cameras, &other);
    assert_eq!(
        [(same.phase, same.reason), (switched.phase, switched.reason)],
        [
            (ConfigChangePhase::Applied, None),
            (ConfigChangePhase::Applied, None)
        ]
    );
    assert!(cameras.has_leg(&other) && !cameras.has_leg(RENUMBERED));
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stored_layouts_follow_a_renumbered_second_camera() {
    if !in_own_process(
        module_path!(),
        "the_stored_layouts_follow_a_renumbered_second_camera",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = returned_renumbered(root.path()).await;
    let engine = &cameras.engine;
    // The first camera has been gone for longer than the layout waits for it.
    let long_ago = std::time::Instant::now().checked_sub(BOUND).unwrap();
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session
            .composition
            .as_mut()
            .unwrap()
            .mark_down_since(long_ago);
    }
    engine.composition_suspend_tick();
    let known_good = engine.known_good.lock().confirmed_target().unwrap().params;
    let mut inner = engine.inner.lock();
    let alone = inner.intent.take_pending().unwrap().projection.input_id;
    let second = |params: StartParams| Some(params.composition?.secondary_input_id);
    let stored = [
        ("running", second(inner.current_params.clone().unwrap())),
        ("asked for", second(inner.intent.intended.clone().unwrap())),
        ("rollback", second(known_good)),
        ("without the first camera", alone),
    ];
    assert_eq!(
        stored,
        [
            "running",
            "asked for",
            "rollback",
            "without the first camera"
        ]
        .map(|settings| (settings, Some(RENUMBERED.to_string())))
    );
    drop(inner);
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}
