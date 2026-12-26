//! A live swap opens the new second camera twice, to probe it and for its leg, and closes
//! the old one. Discovery misses each of them meanwhile. Both are still plugged in, and
//! `list-devices` says so for as long as the USB unit discovery verified stands at its port.

use super::super::camera_identity::number_taken::{taker, T};
use super::super::camera_identity::{
    a_leaves_the_bus, in_own_process, on_close, on_open, opened_ports, rebind_clock, recovery_pass,
    replace_a_by_twin, unplug_a, A,
};
use super::*;
use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
use crate::engine::held_devices::Opener;
use cerastream_ipc::messages::ConfigChangePhase;

type Seen = Arc<parking_lot::Mutex<Vec<(&'static str, bool)>>>;

fn lists_a(engine: &Engine) -> bool {
    let devices = engine.list_devices_result().devices;
    devices.iter().any(|row| row.input_id == A)
}

/// Swaps A in. The kernel driver lets go of A's node at the probe, and discovery misses A
/// from there on. `probing` runs once the probe has opened A, `probed` once it has closed
/// it. Whether `list-devices` names A at each step.
fn swap_to_a(
    cameras: &Cameras,
    probing: fn(),
    probed: fn(),
) -> (ConfigChangePhase, Vec<(&'static str, bool)>) {
    let seen = Seen::default();
    let note = {
        let (engine, seen) = (Arc::clone(&cameras.engine), Arc::clone(&seen));
        move |step| {
            let listed = lists_a(&engine);
            seen.lock().push((step, listed));
        }
    };
    on_open({
        let (engine, note) = (Arc::clone(&cameras.engine), note.clone());
        let others = [cameras.primary.clone(), cameras.secondary.clone()];
        move || {
            discover(&engine, &others.each_ref());
            probing();
            note("probing");
        }
    });
    on_close(opened_ports().len(), move || {
        note("probed");
        probed();
        on_open(move || note("opening"));
    });
    let result = swap_in(cameras, A);
    let mut seen = std::mem::take(&mut *seen.lock());
    seen.push(("after", lists_a(&cameras.engine)));
    (result.phase, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swapped_in_camera_stays_listed() {
    if !in_own_process(module_path!(), "a_swapped_in_camera_stays_listed") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = swap_bench(root.path(), Some(BOUND)).await;
    let (phase, seen) = swap_to_a(&cameras, || (), || ());
    let steps = ["probing", "probed", "opening", "after"];
    assert_eq!(seen, steps.map(|step| (step, true)));
    assert_eq!(phase, ConfigChangePhase::Applied);
    assert!(cameras.has_leg(A));
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}

/// The new camera's leg cannot open it, so the old one stays. Discovery needs a moment to
/// list the new one again. If it never does, that camera is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_whose_swap_fails_stays_listed_until_discovery_has_it_back() {
    if !in_own_process(
        module_path!(),
        "a_camera_whose_swap_fails_stays_listed_until_discovery_has_it_back",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = swap_bench(root.path(), Some(BOUND)).await;
    let clock = rebind_clock(&cameras.engine);
    let (phase, seen) = swap_to_a(&cameras, || (), a_leaves_the_bus);
    assert_eq!(
        seen,
        ["probing", "probed", "after"].map(|step| (step, true))
    );
    assert_eq!(phase, ConfigChangePhase::Reverted);
    assert!(cameras.has_leg(&cameras.secondary.id) && !cameras.has_leg(A));
    *clock.lock() += Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    assert!(!lists_a(&cameras.engine));
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}

/// A camera unplugged during its swap or just after a failed one, or replaced by its twin
/// on the same port, is gone from `list-devices` at the very next answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_unplugged_around_its_swap_is_not_listed() {
    if !in_own_process(
        module_path!(),
        "a_camera_unplugged_around_its_swap_is_not_listed",
    ) {
        return;
    }
    for gone in [unplug_a, replace_a_by_twin] {
        for during in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let cameras = swap_bench(root.path(), Some(BOUND)).await;
            rebind_clock(&cameras.engine);
            let (phase, seen) = if during {
                swap_to_a(&cameras, gone, || ())
            } else {
                swap_to_a(&cameras, || (), a_leaves_the_bus)
            };
            assert_eq!(phase, ConfigChangePhase::Reverted);
            assert_eq!(seen[0].0, "probing");
            for (step, listed) in seen {
                assert_eq!(listed, !during, "{step}");
            }
            if !during {
                gone();
            }
            assert!(!lists_a(&cameras.engine));
            cameras.pipeline.set_state(gst::State::Null).unwrap();
        }
    }
}

/// The camera a swap takes out is closed by the engine, not unplugged. It stays listed, and
/// what is listed can be picked: the operator may take it straight back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swapped_out_camera_stays_listed_and_can_be_picked_again() {
    if !in_own_process(
        module_path!(),
        "a_swapped_out_camera_stays_listed_and_can_be_picked_again",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let a = h264_camera_a(root.path());
    let cameras = Cameras::new(true, source());
    let clock = rebind_clock(&cameras.engine);
    let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    let other = cameras.secondary.clone();
    let mut apply = Peer::connect(&cameras.server).await;
    let mut attempt = 0;
    let mut swap = async |id: &str| {
        attempt += 1;
        *cameras.engine.layout_test_spec.lock() = Some(named(id, source()));
        let reply = apply
            .call(
                "change-config",
                json!({"stream_id":cameras.stream,"attempt_id":format!("swap-{attempt}"),
                    "composition":{"secondary_input_id":id,"layout":"pip-top-right"}}),
            )
            .await;
        assert_eq!(reply["result"]["phase"], "applied", "{id}: {reply}");
        assert!(cameras.has_leg(id));
        // The driver lets go of A's node at its open, and has not bound it again yet.
        discover(&cameras.engine, &[&cameras.primary, &other]);
        if id == A {
            // A streams for a while: its own swap no longer explains that discovery misses it.
            *clock.lock() += window;
        }
    };
    discover(&cameras.engine, &[&cameras.primary, &other, &a]);
    swap(A).await;
    swap(&other.id).await;
    assert!(!cameras.has_leg(A) && lists_a(&cameras.engine));
    swap(A).await;
    swap(&other.id).await;
    assert!(lists_a(&cameras.engine));
    *clock.lock() += window;
    assert!(!lists_a(&cameras.engine), "it never came back");
    discover(&cameras.engine, &[&cameras.primary, &other, &a]);
    swap(A).await;
    swap(&other.id).await;
    assert!(lists_a(&cameras.engine));
    unplug_a();
    assert!(!lists_a(&cameras.engine), "unplugged");
}

/// A camera's ID follows its number. One that a swap closes and that comes back under another
/// number is still one camera, during its next swap and after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_renumbered_between_two_swaps_is_listed_once() {
    if !in_own_process(
        module_path!(),
        "a_camera_renumbered_between_two_swaps_is_listed_once",
    ) {
        return;
    }
    const RENUMBERED: &str = "/dev/video5";
    let root = tempfile::tempdir().unwrap();
    let a = h264_camera_a(root.path());
    let renumbered = DiscoveredDevice {
        id: RENUMBERED.into(),
        path: Some(RENUMBERED.into()),
        ..a.clone()
    };
    let cameras = Cameras::new(true, source());
    let _clock = rebind_clock(&cameras.engine);
    let (primary, other) = (cameras.primary.clone(), cameras.secondary.clone());
    for camera in [&a, &renumbered] {
        discover(&cameras.engine, &[&primary, &other, camera]);
        for id in [&camera.id, &other.id] {
            *cameras.engine.layout_test_spec.lock() = Some(named(id, source()));
            assert_eq!(swap_in(&cameras, id).phase, ConfigChangePhase::Applied);
            // The driver has not bound the camera's node again yet.
            discover(&cameras.engine, &[&primary, &other]);
            let rows = cameras.engine.list_devices_result().devices;
            let mut listed: Vec<_> = rows.into_iter().map(|row| row.input_id).collect();
            listed.retain(|row| row == A || row == RENUMBERED);
            assert_eq!(listed, [camera.id.as_str()], "after the swap to {id}");
        }
    }
}

/// A layout change may start and end while a rejoin of the second camera is still opening
/// it. The change opens no camera, so the rejoin is not over with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_change_does_not_end_the_rejoin_it_overlaps() {
    if !in_own_process(
        module_path!(),
        "a_layout_change_does_not_end_the_rejoin_it_overlaps",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = swap_bench(root.path(), Some(BOUND)).await;
    let clock = rebind_clock(&cameras.engine);
    let (phase, _) = swap_to_a(&cameras, || (), || ());
    assert_eq!(phase, ConfigChangePhase::Applied);
    let rejoin = |step: fn(&mut crate::engine::Session)| {
        step(cameras.engine.inner.lock().session.as_mut().unwrap());
    };
    // The rejoin has opened A, which no leg holds now.
    rejoin(|session| {
        let mut legs = session.legs.iter_mut();
        let leg = legs.find(|leg| leg.id == A).unwrap();
        let camera = leg.held_device.take().unwrap();
        let ctx = session.rebind.as_mut().unwrap();
        ctx.keep_listed(camera, Opener::Rejoin, None);
    });
    let layout_only = swap_in(&cameras, A);
    assert_eq!(layout_only.phase, ConfigChangePhase::Applied);
    let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    *clock.lock() += window;
    assert!(lists_a(&cameras.engine), "the rejoin still runs");
    rejoin(|session| session.opening_over(A, Opener::Rejoin));
    assert!(lists_a(&cameras.engine));
    *clock.lock() += window;
    assert!(!lists_a(&cameras.engine));
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}

/// A second camera that stops sending is waited for while it is plugged in: another camera
/// that has its number does not join the layout. Once it is unplugged, that one replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_second_camera_is_replaced_only_once_it_is_unplugged() {
    if !in_own_process(
        module_path!(),
        "a_lost_second_camera_is_replaced_only_once_it_is_unplugged",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut cameras = swap_bench(root.path(), Some(BOUND)).await;
    rebind_clock(&cameras.engine);
    assert_eq!(swap_in(&cameras, A).phase, ConfigChangePhase::Applied);
    REJOIN_SPEC.lock().retain(|(at, _)| at != &cameras.pipeline);
    cameras.secondary.id = A.into();
    cameras.bus_error().await;
    let other = taker(&["video/x-h264"]);
    discover(&cameras.engine, &[&cameras.primary, &other]);
    let opens = opened_ports().len();
    recovery_pass(&cameras.engine);
    assert_eq!(opened_ports()[opens..], []);
    assert!(cameras.degraded(A) && !cameras.has_leg(A));

    unplug_a();
    recovery_pass(&cameras.engine);
    assert_eq!(opened_ports().last(), Some(&Some(T)));
    assert!(cameras.has_leg(A));
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}

/// The second camera of a layout hangs, still plugged in, and the first one is replugged and
/// gets its number. That one returns to its own place, though its next try is not due at once,
/// and the second one is waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_camera_on_a_hung_second_ones_number_returns_to_its_place() {
    if !in_own_process(
        module_path!(),
        "a_first_camera_on_a_hung_second_ones_number_returns_to_its_place",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cameras = swap_bench(root.path(), Some(BOUND)).await;
    let engine = &cameras.engine;
    let clock = rebind_clock(engine);
    assert_eq!(swap_in(&cameras, A).phase, ConfigChangePhase::Applied);
    REJOIN_SPEC.lock().retain(|(at, _)| at != &cameras.pipeline);
    let back = taker(&["video/x-h264"]);
    let first = &cameras.primary.id;
    let second = {
        let mut inner = engine.inner.lock();
        inner.intent.intended = inner.current_params.clone();
        let session = inner.session.as_mut().unwrap();
        session.cameras.set_identity(first, stable_identity(&back));
        let ctx = session.rebind.as_mut().unwrap();
        // The bench builds only the second camera anew.
        let build = ctx.builds[A].with_selected(first.clone());
        ctx.builds.insert(first.clone(), build);
        ctx.previous_present.extend(stable_identity(&back));
        let due = *clock.lock() + Duration::from_secs(1);
        ctx.lanes.entry(first.clone()).or_default().next_due = Some(due);
        session.cameras.identity(A).unwrap()
    };
    let router = CaptureErrorRouter::live(Arc::clone(&engine.inner));
    for id in [A, first] {
        let read = cameras.source_of(id);
        router.route(Some(read.upcast_ref()), "read failed");
    }
    discover(engine, &[&back]);
    for returned in [false, true] {
        recovery_pass(engine);
        assert_eq!(cameras.has_leg(A), returned);
        assert!(cameras.degraded(&second));
        *clock.lock() += Duration::from_secs(1);
    }
    assert_eq!(opened_ports().last(), Some(&Some(T)));
    {
        let inner = engine.inner.lock();
        let layout = inner.session.as_ref().unwrap().composition.as_ref();
        let layout = layout.unwrap();
        assert_eq!(
            [&layout.primary_input_id, &layout.secondary_input_id],
            [A, &second]
        );
    }
    cameras.pipeline.set_state(gst::State::Null).unwrap();
}
