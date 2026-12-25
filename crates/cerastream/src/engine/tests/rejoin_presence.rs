//! A rejoin opens its camera twice, to probe it and for its leg, and no leg holds it until
//! the rejoin is committed. The camera is still plugged in, and `list-devices` says so for
//! as long as the USB unit discovery verified stands at its port, and no longer.

use super::change_presence::{discovery_lists, listed};
use super::number_taken::{streaming, taker};
use super::*;
use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;

type Listed = Arc<parking_lot::Mutex<Vec<(&'static str, Vec<String>)>>>;

/// One rejoin of A whose leg gets no picture. The kernel driver lets go of A's node at the
/// probe, and discovery lists nothing from there on; `during` runs right after.
fn silent_rejoin(engine: &Arc<Engine>, during: fn()) -> Vec<(&'static str, Vec<String>)> {
    let seen = Listed::default();
    let note = {
        let (engine, seen) = (Arc::clone(engine), Arc::clone(&seen));
        move |step| {
            let cameras = listed(&engine);
            seen.lock().push((step, cameras));
        }
    };
    let probe = opened_ports().len();
    BUS.lock().as_mut().unwrap().on_open = Some(Box::new({
        let (engine, note) = (Arc::clone(engine), note.clone());
        move || {
            discovery_lists(&engine, vec![]);
            during();
            note("probing");
        }
    }));
    on_close(probe, {
        let note = note.clone();
        move || {
            note("probed");
            let opening = note.clone();
            {
                let mut bus = BUS.lock();
                let bus = bus.as_mut().unwrap();
                bus.silence_next_decoder = true;
                bus.on_open = Some(Box::new(move || opening("opening")));
            }
            on_close(probe + 1, move || note("closed"));
        }
    });
    recovery_pass(engine);
    let mut seen = std::mem::take(&mut *seen.lock());
    seen.push(("failed", listed(engine)));
    seen
}

fn attempts(engine: &Engine) -> u32 {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    session.rebind.as_ref().unwrap().lanes[A].fast_attempts
}

/// The live leg of `camera` reports that its read ended.
fn route_loss(engine: &Engine, camera: &str, reason: &str) {
    let source = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let leg = session.legs.iter().find(|leg| leg.id == camera).unwrap();
        let source = |element: &&gst::Element| element.is::<FirstMatchCamera>();
        leg.elements.iter().find(source).unwrap().clone()
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner)).route(Some(source.upcast_ref()), reason);
}

/// The ROCK's alternating "detected again" and "source lost" after a replug: each attempt
/// to bring A back took it out of `list-devices`, and discovery put it back after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_stays_listed_through_failing_rejoins() {
    if !in_own_process(
        module_path!(),
        "a_camera_stays_listed_through_failing_rejoins",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = Arc::new(standing_by(&fixture).await);
    let a = discovered(A, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"));
    let clock = rebind_clock(&engine);
    for attempt in 1..=2 {
        let steps = ["probing", "probed", "opening", "closed", "failed"];
        let expected = steps.map(|step| (step, vec![A.to_string()]));
        assert_eq!(silent_rejoin(&engine, || ()), expected, "{attempt}");
        assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
        engine.capture_rebind_tick();
        assert_eq!(attempts(&engine), attempt, "none before A is back");
        discovery_lists(&engine, vec![a.clone()]);
        assert_eq!(listed(&engine), [A], "{attempt}: discovery lists it again");
    }

    // The kernel can give the camera another number. It is there once, as discovery has it.
    silent_rejoin(&engine, || ());
    let interface = root().join("sys/devices/usb5/5-1/5-1:1.0");
    discovery_lists(&engine, vec![discovered("/dev/video5", "5-1", &interface)]);
    assert_eq!(listed(&engine), ["/dev/video5"]);

    // A camera that never comes back from an attempt is lost, wherever its unit stands.
    discovery_lists(&engine, vec![]);
    assert_eq!(listed(&engine), [A]);
    *clock.lock() += Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    assert!(listed(&engine).is_empty());

    discovery_lists(&engine, vec![a]);
    engine.capture_rebind_tick();
    discovery_lists(&engine, vec![]);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(listed(&engine), [A], "its leg holds it");
    unplug_a();
    route_loss(&engine, A, "unplugged");
    assert!(listed(&engine).is_empty(), "unplugged right after it");
    engine.stop(None).await.expect("the stream stops");
}

/// A comes back under another number, stops sending while plugged in, and is tried again
/// under its old number, all before the first rejoin is forgotten. It is one camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_renumbered_between_two_rejoins_is_listed_once() {
    if !in_own_process(
        module_path!(),
        "a_camera_renumbered_between_two_rejoins_is_listed_once",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = Arc::new(standing_by(&fixture).await);
    let _clock = rebind_clock(&engine);
    let interface = root().join("sys/devices/usb5/5-1/5-1:1.0");
    let a = discovered(A, "5-1", &interface);
    let renumbered = DiscoveredDevice {
        serial: a.serial.clone(),
        ..discovered("/dev/video5", "5-1", &interface)
    };
    discovery_lists(&engine, vec![renumbered]);
    recovery_pass(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some("/dev/video5"));
    route_loss(&engine, "/dev/video5", "read failed");
    discovery_lists(&engine, vec![a]);
    for (step, cameras) in silent_rejoin(&engine, || ()) {
        assert_eq!(cameras, [A], "{step}");
    }
    engine.stop(None).await.expect("the stream stops");
}

/// A streams through libuvc, which takes its node away, and the kernel gives the free number
/// to C when that is plugged in again. C keeps the ID the stream knows it by.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_back_on_the_number_of_a_live_one_keeps_its_id() {
    if !in_own_process(
        module_path!(),
        "a_camera_back_on_the_number_of_a_live_one_keeps_its_id",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let cameras = vec![bench(fixture.root()), h265_camera()];
    let mut returned = cameras[1].clone();
    let engine = Arc::new(engine_with(&fixture, cameras));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.expect("the Start streams A");
    let both_listed = |step| {
        let mut cameras = listed(&engine);
        cameras.sort();
        assert_eq!(cameras, [A, C], "{step}");
    };
    discovery_lists(&engine, vec![]);
    both_listed("both are open");

    route_loss(&engine, C, "unplugged");
    let interface = plug("7-1", "7", "4", "Z9Y8X7W6V5", false);
    returned.usb_attachment = discovered(A, "7-1", &interface).usb_attachment;
    returned.id = A.into();
    returned.path = Some(A.into());
    discovery_lists(&engine, vec![returned]);
    both_listed("C is back on A's number");
    let before = opened_ports().len();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !waiting(&engine).0.is_empty() {
        assert!(Instant::now() < deadline, "C is not opened again");
        engine.capture_rebind_tick();
    }
    let opened = opened_ports().split_off(before);
    assert!(!opened.is_empty() && opened.iter().all(|port| *port == Some("7-1")));
    discovery_lists(&engine, vec![]);
    both_listed("both are open again");
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    engine.stop(None).await.expect("the stream stops");
}

/// Two cameras of one model can report one serial. A pass that finds A tries A alone. Right
/// after a failed attempt discovery misses A, and the next pass leaves the twin it finds
/// alone: A is still plugged in, and listed. Once A is unplugged, the twin is tried for the
/// same route, and does not keep A listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_is_tried_only_once_the_camera_is_unplugged() {
    if !in_own_process(
        module_path!(),
        "a_twin_is_tried_only_once_the_camera_is_unplugged",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = Arc::new(standing_by(&fixture).await);
    let a = discovered(A, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"));
    let twin = DiscoveredDevice {
        serial: a.serial.clone(),
        ..discovered("/dev/video5", "6-1", &plug("6-1", "6", "9", SERIAL, false))
    };
    discovery_lists(&engine, vec![a, twin.clone()]);
    let probe = opened_ports().len();
    on_open({
        let engine = Arc::clone(&engine);
        move || discovery_lists(&engine, vec![twin])
    });
    on_close(probe, || {
        BUS.lock().as_mut().unwrap().silence_next_decoder = true;
    });
    recovery_pass(&engine);
    assert_eq!(opened_ports()[probe..], [Some("5-1"); 2]);
    recovery_pass(&engine);
    assert_eq!(opened_ports()[probe..], [Some("5-1"); 2], "A is plugged in");
    let mut cameras = listed(&engine);
    cameras.sort();
    assert_eq!(cameras, [A, "/dev/video5"]);

    unplug_a();
    let seen = Listed::default();
    on_open({
        let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
        move || {
            discovery_lists(&engine, vec![]);
            let cameras = listed(&engine);
            seen.lock().push(("trying the twin", cameras));
        }
    });
    recovery_pass(&engine);
    let expected = vec!["/dev/video5".to_string()];
    assert_eq!(*seen.lock(), [("trying the twin", expected)]);
    engine.stop(None).await.expect("the stream stops");
}

/// A camera unplugged during a rejoin or just after one, or swapped for its twin on the
/// same port, is gone from `list-devices` at the very next answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_unplugged_around_a_rejoin_is_not_listed() {
    if !in_own_process(
        module_path!(),
        "a_camera_unplugged_around_a_rejoin_is_not_listed",
    ) {
        return;
    }
    for gone in [unplug_a, replace_a_by_twin] {
        for during in [true, false] {
            let fixture = Fixture::new();
            let engine = Arc::new(standing_by(&fixture).await);
            rebind_clock(&engine);
            let seen = silent_rejoin(&engine, if during { gone } else { || () });
            if during {
                assert_eq!(seen[0].0, "probing");
                for (step, cameras) in seen {
                    assert!(cameras.is_empty(), "{step}: {cameras:?}");
                }
            } else {
                assert_eq!(listed(&engine), [A]);
                gone();
                assert!(listed(&engine).is_empty());
            }
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A settings change while a backup is on air can replace the stream right after a failed
/// rejoin of A, before discovery lists A again. No graph held A, and it never left. If another
/// camera has its number by then, the list names that one all the time, as A is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_right_after_a_failed_rejoin_keeps_the_camera_listed() {
    if !in_own_process(
        module_path!(),
        "a_change_right_after_a_failed_rejoin_keeps_the_camera_listed",
    ) {
        return;
    }
    for taken in [false, true] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, true).await;
        route_loss(&engine, A, "read failed");
        assert_eq!(active_input(&engine).as_deref(), Some(C));
        silent_rejoin(&engine, || ());
        let mut expected = [C, A].map(str::to_string).to_vec();
        if taken {
            discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
            expected.reverse();
        }
        assert_eq!(listed(&engine), expected, "taken: {taken}, before");
        let seen = Listed::default();
        BUS.lock().as_mut().unwrap().on_connect = Some(Box::new({
            let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
            move || {
                let cameras = listed(&engine);
                seen.lock().push(("connecting", cameras));
            }
        }));
        let apply = serde_json::json!({"resolution": "1920x1080"});
        let apply = engine.change_config(serde_json::from_value(apply).unwrap());
        let result = apply.await;
        let expected = [("connecting", expected)];
        assert_eq!(*seen.lock(), expected, "taken: {taken}, {result:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}
