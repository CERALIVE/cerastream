//! A rejoin opens its camera twice, to probe it and for its leg, and no leg holds it until
//! the rejoin is committed. The camera is still plugged in, and `list-devices` says so for
//! as long as the USB unit discovery verified stands at its port, and no longer.

use super::change_presence::{discovery_lists, listed, rebuild, Change};
use super::lost_together::settle;
use super::number_taken::{on_air, open_cameras, streaming, taker};
use super::*;
use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
use cerastream_ipc::messages::ConfigChangePhase;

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

/// A refused every try, so the next one is far away. If it is plugged in again meanwhile, it does not wait
/// for that, also if nothing saw it gone. Only right after a try it can be the engine's own doing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_is_plugged_in_again_does_not_wait_out_a_long_pause() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_is_plugged_in_again_does_not_wait_out_a_long_pause",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = Arc::new(standing_by(&fixture).await);
    let clock = rebind_clock(&engine);
    let interface = root().join("sys/devices/usb5/5-1/5-1:1.0");
    discovery_lists(&engine, vec![discovered(A, "5-1", &interface)]);
    let now = *clock.lock();
    {
        let mut inner = engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        let own =
            cerastream_core::sources::stable_identity(&discovered(A, "5-1", &interface)).unwrap();
        ctx.last_self_release.insert(own, now);
        let lane = ctx.lanes.entry(A.into()).or_default();
        (0..9).for_each(|_| lane.on_failed_probe(now));
    }
    let tried = opened_ports().len();
    // The kernel driver lets go of the node for a try, and takes it back.
    for listed in [vec![], vec![discovered(A, "5-1", &interface)]] {
        discovery_lists(&engine, listed);
        recovery_pass(&engine);
    }
    assert_eq!(opened_ports().len(), tried, "the pause goes on");

    unplug_a();
    let interface = plug("5-1", "5", "7", SERIAL, false);
    discovery_lists(&engine, vec![discovered(A, "5-1", &interface)]);
    recovery_pass(&engine);
    assert_eq!(opened_ports().len(), tried, "a failed try can do that too");
    *clock.lock() += Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    recovery_pass(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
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
/// after a failed attempt discovery misses A, and the next pass tries the twin it finds. A
/// is still plugged in meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_tried_for_the_same_route_does_not_hide_the_camera() {
    if !in_own_process(
        module_path!(),
        "a_twin_tried_for_the_same_route_does_not_hide_the_camera",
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
    let seen = Listed::default();
    BUS.lock().as_mut().unwrap().on_open = Some(Box::new({
        let engine = Arc::clone(&engine);
        move || discovery_lists(&engine, vec![twin])
    }));
    on_close(probe, {
        let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
        move || {
            BUS.lock().as_mut().unwrap().silence_next_decoder = true;
            on_close(probe + 1, move || {
                BUS.lock().as_mut().unwrap().on_open = Some(Box::new(move || {
                    discovery_lists(&engine, vec![]);
                    let cameras = listed(&engine);
                    seen.lock().push(("trying the twin", cameras));
                }));
            });
        }
    });
    recovery_pass(&engine);
    assert_eq!(opened_ports()[probe..], [Some("5-1"); 2]);
    recovery_pass(&engine);
    let expected = [A, "/dev/video5"].map(str::to_string).to_vec();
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

/// A, and C with an H.265 mode of each of these sizes.
pub(super) fn beside_a(fixture: &Fixture, sizes: &[(u32, u32)]) -> Engine {
    let a = bench(fixture.root());
    let mode = |&(w, h)| CapsEntry::new("video/x-h265").dims(w, h).framerate("30/1");
    let entries: Vec<_> = sizes.iter().map(mode).collect();
    let c = h265_camera()
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries);
    engine_with(fixture, vec![a, c])
}

/// C, the backup, is smaller than the resolution that is set. It is opened at the size it has, at
/// a Start and through a change while it is on air, also without a set frame rate, and also if its
/// size is none of the engine's. That A was just tried again, and failed, makes no difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smaller_backup_is_used_at_any_resolution() {
    if !in_own_process(module_path!(), "a_smaller_backup_is_used_at_any_resolution") {
        return;
    }
    let mut wrong = Vec::new();
    for (width, rate) in [(852, None), (640, None), (640, Some(30.0))] {
        let case = format!("{width}x480, rate {rate:?}");
        for failed_rejoin in [false, true] {
            let fixture = Fixture::new();
            let engine = Arc::new(beside_a(&fixture, &[(width, 480)]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", None);
            params.input_id = Some(A.into());
            params.framerate = rate;
            let started = engine.start(params.clone()).await;
            started.expect("the Start streams A");
            engine.force_known_good(params);
            route_loss(&engine, A, "read failed");
            if failed_rejoin {
                silent_rejoin(&engine, || ());
            }
            let apply = serde_json::json!({"resolution": "1920x1080"});
            let apply = engine.change_config(serde_json::from_value(apply).unwrap());
            let result = apply.await.expect("the Apply runs");
            if result.phase != ConfigChangePhase::Applied {
                let reason = &result.reason;
                wrong.push(format!("{case}, failed rejoin {failed_rejoin}: {reason:?}"));
            }
            assert_eq!(on_air(&engine).0, C, "{case}");
            if rate.is_some() && result.phase == ConfigChangePhase::Applied {
                let inner = engine.inner.lock();
                let source = inner.session.as_ref().unwrap().active_source_mode();
                let source = source.expect("status shows the camera's own mode");
                let shown = (source.width, source.height, source.rescaled);
                assert_eq!(shown, (width, 480, true), "{case}");
            }
            engine.stop(None).await.expect("the stream stops");
        }

        let fixture = Fixture::new();
        let engine = beside_a(&fixture, &[(width, 480)]);
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        params.resolution = Some("1920x1080".into());
        params.framerate = rate;
        engine.start(params).await.expect("the Start streams A");
        if open_cameras(&engine).len() != 2 {
            wrong.push(format!("{case}, a Start: waits for {:?}", waiting(&engine)));
        }
        engine.stop(None).await.expect("the stream stops");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn check_open_camera(engine: &Engine, id: &str, backup_width: i32) {
    let (media, width, height, port) = match id {
        A => ("video/x-h264", 1920, 1080, "5-1"),
        C => ("video/x-h265", backup_width, 480, "7-1"),
        _ => panic!("unexpected input {id}"),
    };
    let caps = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let leg = session
            .legs
            .iter()
            .find(|l| l.id == id && l.is_capture)
            .unwrap();
        let device = leg.held_device.as_ref().unwrap();
        assert_eq!(device.id, id);
        assert_eq!(device.physical_group_id, Some(format!("usb:{port}")));
        leg.elements[0]
            .static_pad("src")
            .unwrap()
            .current_caps()
            .unwrap()
    };
    assert!(caps.is_fixed());
    let row = caps.structure(0).unwrap();
    assert_eq!(row.name().as_str(), media);
    assert_eq!(row.get::<i32>("width").unwrap(), width);
    assert_eq!(row.get::<i32>("height").unwrap(), height);
    assert_eq!(
        row.get::<gst::Fraction>("framerate").unwrap(),
        gst::Fraction::new(30, 1)
    );
}

fn check_scaled(engine: &Engine, id: &str, output: &str, backup_width: i32) {
    assert_eq!(on_air(engine).0, id);
    check_open_camera(engine, id, backup_width);
    super::super::recorded_camera::check_program(engine, output, 30);
}

/// A reopens beside working C and takes over immediately if C stops sending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_no_camera_has_is_applied() {
    if !in_own_process(module_path!(), "a_size_that_no_camera_has_is_applied") {
        return;
    }
    const SMALL: &[(u32, u32)] = &[(852, 480)];
    const LARGE_AND_SMALL: &[(u32, u32)] = &[(1920, 1080), (640, 480)];
    for (sizes, size, rate) in [
        (SMALL, "3840x2160", None),
        (SMALL, "3840x2160", Some(30.0)),
        (SMALL, "1280x720", None),
        (LARGE_AND_SMALL, "1280x720", None),
        (LARGE_AND_SMALL, "1280x720", Some(30.0)),
    ] {
        for (a_is_lost, adapted) in [(false, false), (true, false), (true, true)] {
            let case = format!(
                "{sizes:?} at {size}, rate {rate:?}, A lost {a_is_lost}, adapted {adapted}"
            );
            let fixture = Fixture::new();
            let engine = Arc::new(beside_a(&fixture, sizes));
            let mut params = uvc_start(&dual_codec_device(), "fixed", None);
            params.input_id = Some(A.into());
            params.framerate = rate;
            let started = engine.start(params.clone()).await;
            started.expect("the Start streams A");
            engine.force_known_good(params);
            assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
            assert!(engine.inner.lock().adapted_backup().is_none(), "{case}");
            if a_is_lost {
                route_loss(&engine, A, "read failed");
                assert_eq!(on_air(&engine), (C.into(), "7-1".into()), "{case}");
                assert_eq!(waiting(&engine).0, [A], "{case}");
                assert!(engine.inner.lock().adapted_backup().is_none(), "{case}");
            }
            if adapted {
                // A read error alone leaves A available to the automatic rebuild.
                let c = engine.device_registry_guard().get(C).unwrap().clone();
                unplug_a();
                discovery_lists(&engine, vec![c.clone()]);
                rebuild(&engine, Change::Automatic).await;
                assert_eq!(waiting(&engine).0, [A], "{case}");
                // Both cameras must be discoverable again for the live edit.
                let interface = plug("5-1", "5", "4", SERIAL, false);
                discovery_lists(&engine, vec![discovered(A, "5-1", &interface), c]);
            }
            let expected = if a_is_lost { (C, "7-1") } else { (A, "5-1") };
            let (before, port) = on_air(&engine);
            assert_eq!((before.as_str(), port.as_str()), expected, "{case}");
            {
                let inner = engine.inner.lock();
                assert_eq!(inner.adapted_backup().is_some(), adapted, "{case}");
                assert_eq!(
                    inner.intent.projection_kind(),
                    adapted.then_some(TransitionKind::Adapt),
                    "{case}"
                );
            }
            let stream = engine.inner.lock().current_stream().unwrap();
            let backup_width = if sizes == SMALL { 852 } else { 640 };
            let apply = serde_json::json!({"resolution": size});
            let apply = engine.change_config(serde_json::from_value(apply).unwrap());
            let result = apply.await.expect("the Apply runs");
            assert_eq!(result.phase, ConfigChangePhase::Applied, "{case}");
            assert_eq!(on_air(&engine).0, before, "{case}");
            check_scaled(&engine, &before, size, backup_width);
            settle(&engine);
            if a_is_lost {
                assert_eq!(on_air(&engine).0, C, "{case}: after A rejoined");
                check_scaled(&engine, C, size, backup_width);
                check_open_camera(&engine, A, backup_width);
                assert_eq!(waiting(&engine), (vec![], vec![]), "{case}");

                route_loss(&engine, C, "read failed");
                assert_eq!(on_air(&engine).0, A, "{case}: immediately after C loss");
                check_scaled(&engine, A, size, backup_width);
                assert_eq!(waiting(&engine).0, [C], "{case}");
                settle(&engine);
                check_open_camera(&engine, C, backup_width);
            }
            assert_eq!(on_air(&engine).0, A, "{case}");
            check_scaled(&engine, A, size, backup_width);
            assert_eq!(engine.inner.lock().current_stream(), Some(stream), "{case}");
            assert_eq!(waiting(&engine), (vec![], vec![]), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}
