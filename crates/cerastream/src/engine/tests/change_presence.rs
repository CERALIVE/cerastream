//! Between the two graphs of a live change no leg holds the camera, and its node is gone
//! or only just back. The camera is still plugged in, and `list-devices` says so for as
//! long as the USB unit discovery verified stands at its port, and no longer.

use super::closed_camera::{back, no_node};
use super::number_taken::{open_cameras, streaming, A_NOW};
use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) enum Change {
    Apply,
    Automatic,
}

/// Each step of a change, and the cameras `list-devices` answered with there.
type Listed = Vec<(&'static str, Vec<String>)>;

pub(super) fn listed(engine: &Engine) -> Vec<String> {
    let devices = engine.list_devices_result().devices;
    devices.into_iter().map(|row| row.input_id).collect()
}

pub(super) fn discovery_lists(engine: &Engine, cameras: Vec<DiscoveredDevice>) {
    *engine.device_registry_guard() = registry_with_devices(cameras);
}

/// Streams A, then rebuilds the stream by `change`, with `between` run as soon as the old
/// graph has closed A. Discovery lists A only if `between` makes it.
async fn listed_through(
    fixture: &Fixture,
    change: Change,
    between: fn(&Engine),
) -> (Arc<Engine>, Listed) {
    let engine = Arc::new(engine_with(fixture, vec![bench(fixture.root())]));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    // The kernel driver let go of A's node when the stream opened it.
    discovery_lists(&engine, vec![]);
    assert_eq!(listed(&engine), [A], "{change:?}: the live stream holds A");

    let seen = Arc::new(parking_lot::Mutex::new(Listed::new()));
    let note = {
        let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
        move |step| {
            let cameras = listed(&engine);
            seen.lock().push((step, cameras));
        }
    };
    // The Start opened A twice: its probe, then the stream's own leg.
    on_close(1, {
        let engine = Arc::clone(&engine);
        move || {
            between(&engine);
            note("closed");
            let connecting = note.clone();
            let mut bus = BUS.lock();
            let bus = bus.as_mut().unwrap();
            bus.on_open = Some(Box::new(move || {
                discovery_lists(&engine, vec![]);
                note("opening");
            }));
            bus.on_connect = Some(Box::new(move || connecting("connecting")));
        }
    });
    rebuild(&engine, change).await;
    let mut seen = std::mem::take(&mut *seen.lock());
    seen.push(("after", listed(&engine)));
    (engine, seen)
}

/// Replaces the live graph by `change`, up to the end of that change.
pub(super) async fn rebuild(engine: &Arc<Engine>, change: Change) {
    match change {
        Change::Apply => {
            let apply = serde_json::json!({"resolution": "1920x1080"});
            let apply = engine.change_config(serde_json::from_value(apply).unwrap());
            apply.await.expect("the Apply runs");
        }
        Change::Automatic => {
            {
                let mut inner = engine.inner.lock();
                let params = inner.current_params.clone().unwrap();
                Engine::request_internal_transition(&mut inner, TransitionKind::Adapt, params);
            }
            run_queued(engine).await;
        }
    }
}

/// Runs the rebuild that is queued, to its end.
pub(super) async fn run_queued(engine: &Arc<Engine>) {
    let (ended, end) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel();
    *engine.recovery_clear_barrier.lock() = Some((ended, held));
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    let ended = tokio::time::timeout(Duration::from_secs(30), end).await;
    ended.expect("the rebuild ends").unwrap();
    resume.send(()).unwrap();
}

/// A comes back to discovery under another number before the new graph opens it.
fn a_returns_renumbered(engine: &Engine) {
    let interface = root().join("sys/devices/usb5/5-1/5-1:1.0");
    discovery_lists(engine, vec![discovered("/dev/video5", "5-1", &interface)]);
}

/// The ROCK's false "camera lost": A was missing from `list-devices` from the old
/// graph's close until the new stream was live. A real unplug right after the change is
/// still a loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_change_keeps_its_camera_listed() {
    if !in_own_process(module_path!(), "a_live_change_keeps_its_camera_listed") {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        for between in [|_: &Engine| (), a_returns_renumbered] {
            let fixture = Fixture::new();
            let (engine, seen) = listed_through(&fixture, change, between).await;
            let steps = ["closed", "opening", "connecting", "after"];
            let expected = steps.map(|step| (step, vec![A.to_string()]));
            assert_eq!(seen, expected, "{change:?}");
            assert_eq!(active_input(&engine).as_deref(), Some(A), "{change:?}");

            unplug_a();
            let source = {
                let inner = engine.inner.lock();
                let pipeline = &inner.session.as_ref().unwrap().pipeline;
                pipeline.by_name(&capture_leg_element_name(A, 0)).unwrap()
            };
            CaptureErrorRouter::live(Arc::clone(&engine.inner))
                .route(Some(source.upcast_ref()), "unplugged");
            assert!(listed(&engine).is_empty(), "{change:?}: unplugged after it");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A camera unplugged while its stream is rebuilt, or swapped for its twin on the same
/// port, is gone from `list-devices` at the very next answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_unplugged_during_a_live_change_is_not_listed() {
    if !in_own_process(
        module_path!(),
        "a_camera_unplugged_during_a_live_change_is_not_listed",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        for gone in [|_: &Engine| unplug_a(), |_: &Engine| replace_a_by_twin()] {
            let fixture = Fixture::new();
            let (engine, seen) = listed_through(&fixture, change, gone).await;
            assert_eq!(seen[0].0, "closed", "{change:?}");
            for (step, cameras) in seen {
                assert!(cameras.is_empty(), "{change:?}, {step}: {cameras:?}");
            }
            engine
                .teardown_bounded(Duration::from_secs(10))
                .await
                .expect("every graph is released");
        }
    }
}

/// A gets a new number as a change closes it, and the new graph has it open again at once. Its
/// node is gone then, but discovery can still have, or only now get, the row for it. That is not
/// a second camera, for `list-devices` or for the next change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_row_of_a_reopened_camera_is_not_another_one() {
    if !in_own_process(
        module_path!(),
        "a_late_row_of_a_reopened_camera_is_not_another_one",
    ) {
        return;
    }
    for before_the_open in [true, false] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, false).await;
        discovery_lists(&engine, vec![]);
        if before_the_open {
            on_close(opened_ports().len() - 1, {
                let engine = Arc::clone(&engine);
                move || {
                    discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
                    on_open(|| no_node(A_NOW));
                }
            });
        }
        rebuild(&engine, Change::Apply).await;
        if !before_the_open {
            discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
            no_node(A_NOW);
        }
        assert_eq!(listed(&engine), [A], "{before_the_open}: after the change");

        rebuild(&engine, Change::Apply).await;
        let a = (A.to_string(), Some("usb:5-1".to_string()));
        assert_eq!(open_cameras(&engine), [a], "{before_the_open}");
        let waits = waiting(&engine).0;
        assert!(waits.is_empty(), "{before_the_open}: waits for {waits:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The other camera input of a USB device has a node of its own while the engine has the first
/// one open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_other_input_of_an_open_camera_stays_listed() {
    if !in_own_process(
        module_path!(),
        "the_other_input_of_an_open_camera_stays_listed",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, false).await;
    has_two_inputs("5-1");
    discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
    let mut cameras = listed(&engine);
    cameras.sort();
    assert_eq!(cameras, [A, A_NOW]);
    engine.stop(None).await.expect("the stream stops");
}
