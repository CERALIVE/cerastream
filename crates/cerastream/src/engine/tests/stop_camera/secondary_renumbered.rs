//! The second camera of a live layout is lost while plugged in and returns under another
//! number. Its ID follows the number, so the layout has to follow it: the live one, and the
//! stored ones that a later change, a rollback or the loss of the first camera starts from.

use super::super::camera_identity::{
    discovered, in_own_process, on_open, opened_ports, plug, rebind_clock, A, SERIAL,
};
use super::*;
use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
use cerastream_ipc::messages::ConfigChangePhase;

const RENUMBERED: &str = "/dev/video5";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_proof_keeps_a_secondary_swapped_during_identity_lookup() {
    if !in_own_process(
        module_path!(),
        "start_proof_keeps_a_secondary_swapped_during_identity_lookup",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = swap_bench(root.path(), Some(BOUND)).await;
    let engine = &cameras.engine;
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.active.clone_from(&cameras.primary.id);
        session.produced.store(2, Ordering::Relaxed);
        session.picture.emit(2);
        session.liveness.record(1);
        session.liveness.record(2);
        engine
            .known_good
            .lock()
            .propose(cameras.params.clone(), None);
    }
    let (entered, lookup) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    *engine.identity_lookup_barrier.lock() = Some((entered, held));
    let worker = Arc::clone(engine);
    let proof = std::thread::spawn(move || worker.known_good_tick());
    reached(lookup, "Start's camera identity lookup").await;
    let result = swap_in(&cameras, A);
    resume.send(()).unwrap();
    joined(proof);
    cameras.pipeline.set_state(gst::State::Null).unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    let mut expected = cameras.params.clone();
    expected.composition.as_mut().unwrap().secondary_input_id = A.into();
    assert_eq!(engine.known_good_confirmed(), Some(expected));
}

/// A live layout whose second camera A stopped sending, and discovery's record of A.
async fn second_camera_lost(root: &std::path::Path) -> (Cameras, DiscoveredDevice) {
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
    (cameras, a)
}

/// `camera` as discovery lists it once the kernel gave it the number of [`RENUMBERED`].
fn renumbered(camera: &DiscoveredDevice) -> DiscoveredDevice {
    DiscoveredDevice {
        id: RENUMBERED.into(),
        path: Some(RENUMBERED.into()),
        ..camera.clone()
    }
}

/// A live layout whose second camera A was lost and is back as [`RENUMBERED`].
async fn returned_renumbered(root: &std::path::Path) -> Cameras {
    let (cameras, a) = second_camera_lost(root).await;
    let engine = &cameras.engine;
    discover(
        engine,
        &[&cameras.primary, &cameras.secondary, &renumbered(&a)],
    );
    engine.capture_rebind_tick();
    assert!(cameras.has_leg(RENUMBERED) && !cameras.has_leg(A));
    cameras
}

/// The inset is one input of the compositor, so one lost camera is one rejoin: its own. The
/// other camera that fits its number or its serial is never opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_lost_second_camera_gets_the_inset_back() {
    if !in_own_process(
        module_path!(),
        "only_the_lost_second_camera_gets_the_inset_back",
    ) {
        return;
    }
    for (case, back_as, other_as) in [
        ("another camera has its number", RENUMBERED, A),
        ("its twin is plugged in", A, RENUMBERED),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (cameras, a) = second_camera_lost(root.path()).await;
        let (back, other) = if back_as == A {
            let twin = discovered(A, "6-1", &plug("6-1", "6", "9", SERIAL, true));
            (a, renumbered(&twin))
        } else {
            let mut other = discovered(A, "8-1", &plug("8-1", "8", "6", "K1L2M3N4O5", true));
            other.serial = Some("UVC_Camera_other".into());
            (renumbered(&a), other)
        };
        discover(
            &cameras.engine,
            &[&cameras.primary, &cameras.secondary, &other, &back],
        );
        let opens = opened_ports().len();
        cameras.engine.capture_rebind_tick();
        assert!(cameras.has_leg(back_as), "{case}");
        assert!(!cameras.has_leg(other_as), "{case}");
        assert_eq!(opened_ports()[opens..], [Some("5-1"); 2], "{case}");
        assert_eq!(cameras.compositor.sink_pads().len(), 2, "{case}");
        cameras.pipeline.set_state(gst::State::Null).unwrap();
    }
}

/// The driver keeps the rejoin in its open. The operator picks that very camera, which is
/// listed under its new number, and is refused. The rejoin still has it open, and only that
/// rejoin's end lets go of its place in `list-devices`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_pick_does_not_unlist_the_camera_a_rejoin_has_open() {
    if !in_own_process(
        module_path!(),
        "a_refused_pick_does_not_unlist_the_camera_a_rejoin_has_open",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (cameras, a) = second_camera_lost(root.path()).await;
    let engine = &cameras.engine;
    let clock = rebind_clock(engine);
    let listed = || {
        let devices = engine.list_devices_result().devices;
        devices.iter().any(|row| row.input_id == RENUMBERED)
    };
    let others = [&cameras.primary, &cameras.secondary];
    discover(engine, &[others[0], others[1], &renumbered(&a)]);
    let (entered, opening) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    on_open(move || {
        entered.send(()).unwrap();
        held.recv_timeout(BOUND).unwrap();
    });
    let tick = cameras.tick();
    reached(opening, "the rejoin's open").await;
    // The kernel driver lets go of the node, so discovery misses the camera once the pick waits.
    let (waiting, go) = cameras.hold("swap-wait", false);
    let unlisted = {
        let engine = Arc::clone(engine);
        let others = others.map(DiscoveredDevice::clone);
        std::thread::spawn(move || {
            waiting.blocking_recv().unwrap();
            discover(&engine, &others.each_ref());
            go.send(()).unwrap();
        })
    };
    let refused = swap_in(&cameras, RENUMBERED);
    joined(unlisted);
    assert_eq!(refused.phase, ConfigChangePhase::Reverted);
    let reason = refused.reason.unwrap();
    assert!(reason.contains("did not reach PLAYING"), "{reason}");
    assert!(listed(), "while the rejoin opens it");
    let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    *clock.lock() += window;
    assert!(listed(), "after the refused pick");

    resume.send(()).unwrap();
    joined(tick);
    assert!(cameras.has_leg(RENUMBERED));
    *clock.lock() += window;
    assert!(listed(), "live again");
    cameras.pipeline.set_state(gst::State::Null).unwrap();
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
