//! While the engine has a USB camera open, its node is gone and its number is free. Another
//! camera plugged in then can get that number. `list-devices` names both, each with its own
//! USB port and formats.

use super::super::orientation_preview::Mjpeg;
use super::change_presence::{discovery_lists, listed, rebuild, Change};
use super::closed_camera::back;
use super::lost_together::{plugged_in, settle};
use super::number_taken::{on_air, stops_sending, streaming, taker, T};
use super::*;
use cerastream_core::sources::stable_identity;
use cerastream_ipc::messages::ConfigChangePhase;

/// The camera that sends H.265 only, plugged in under A's number.
fn other_camera_on_a() -> DiscoveredDevice {
    DiscoveredDevice {
        id: A.into(),
        path: Some(A.into()),
        ..h265_camera()
    }
}

/// Each row's number, USB port and formats.
fn rows(engine: &Engine) -> Vec<(String, Option<String>, Vec<String>)> {
    let devices = engine.list_devices_result().devices.into_iter();
    let row = |row: cerastream_ipc::messages::CaptureDevice| {
        let caps = row.caps.unwrap_or_default().into_iter();
        let formats = caps.filter_map(|cap| cap.media_type).collect();
        (row.input_id, row.physical_group_id, formats)
    };
    devices.map(row).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_on_an_open_cameras_number_shows_its_own_formats() {
    if !in_own_process(
        module_path!(),
        "a_camera_on_an_open_cameras_number_shows_its_own_formats",
    ) {
        return;
    }
    for live in [true, false] {
        let fixture = Fixture::new();
        let engine = if live {
            let engine = engine_with(&fixture, vec![bench(fixture.root())]);
            let mut params = uvc_start(&dual_codec_device(), "fixed", None);
            params.input_id = Some(A.into());
            engine.start(params).await.expect("the Start streams A");
            Arc::new(engine)
        } else {
            Arc::new(standing_by(&fixture).await)
        };
        let _clock = rebind_clock(&engine);
        if !live {
            // A rejoin opens A, and its leg gets no picture.
            let probe = opened_ports().len();
            on_close(probe, || {
                BUS.lock().as_mut().unwrap().silence_next_decoder = true;
            });
            recovery_pass(&engine);
            assert_eq!(opened_ports()[probe..], [Some("5-1"); 2]);
        }
        discovery_lists(&engine, vec![]);
        let formats = ["video/x-h264", "video/x-h265", "image/jpeg"];
        let a = (
            A.into(),
            Some("usb:5-1".into()),
            formats.map(String::from).into(),
        );
        assert_eq!(
            rows(&engine),
            std::slice::from_ref(&a),
            "live={live}: A, which discovery misses"
        );

        discovery_lists(&engine, vec![other_camera_on_a()]);
        // The number is A's as long as the engine has A open. Then the other one has a name of
        // its own, and both are listed.
        let name = stable_identity(&other_camera_on_a()).filter(|_| live);
        let other = (
            name.unwrap_or(A.into()),
            Some("usb:7-1".into()),
            vec!["video/x-h265".into()],
        );
        let both = [other].into_iter().chain(live.then_some(a));
        let both: Vec<_> = both.collect();
        assert_eq!(rows(&engine), both, "live={live}: the other camera");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// `camera` was closed: its driver is back, and with it a node, `id`.
fn released(camera: &DiscoveredDevice, id: &str) -> DiscoveredDevice {
    let row = DiscoveredDevice {
        hardware_serial: camera.hardware_serial.clone(),
        ..numbered(camera, id)
    };
    let name = id.trim_start_matches("/dev/");
    let class = root().join("sys/class/video4linux").join(name);
    let interface = std::fs::read_link(class.join("device")).unwrap();
    std::fs::create_dir_all(interface.join("video4linux").join(name)).unwrap();
    std::os::unix::fs::symlink("uvcvideo", interface.join("driver")).unwrap();
    let bus = root().join("sys/bus/usb/devices");
    std::os::unix::fs::symlink(&interface, bus.join(interface.file_name().unwrap())).unwrap();
    row
}

/// The USB port of the camera behind each open ID.
pub(super) fn behind(engine: &Engine) -> Vec<(String, String)> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let known = |id: &str| session.cameras.place(id).unwrap().camera().unwrap();
    let cameras = session.legs.iter().filter(|leg| leg.is_capture);
    let mut ports: Vec<_> = cameras
        .map(|leg| {
            let on_node = || UsbAttachment::for_node(&root(), known(&leg.id)).unwrap();
            let held = leg.held_device.as_deref();
            let unit = held.map(|camera| camera.usb_attachment.clone().unwrap());
            (leg.id.clone(), unit.unwrap_or_else(on_node).port)
        })
        .collect();
    ports.sort();
    ports
}

/// A mode switch closes both cameras, and each gets the other's number back. The stream
/// still shows the one that was picked, whether the switch works or is rolled back, and the
/// other one is opened again. Discovery can list them only after the new stream is built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_switch_after_which_two_cameras_traded_numbers_keeps_the_pick() {
    if !in_own_process(
        module_path!(),
        "a_mode_switch_after_which_two_cameras_traded_numbers_keeps_the_pick",
    ) {
        return;
    }
    gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, Mjpeg::static_type()).unwrap();
    let decoder = gst::ElementFactory::find("jpegdec").unwrap();
    for (fails, late) in [(false, false), (false, true), (true, false), (true, true)] {
        let step = format!("fails: {fails}, late: {late}");
        // Without a JPEG decoder the switch is rolled back.
        decoder.set_rank(if fails {
            gst::Rank::NONE
        } else {
            gst::Rank::PRIMARY
        });
        let fixture = Fixture::new();
        let serial = |serial: &str, camera| DiscoveredDevice {
            hardware_serial: Some(serial.into()),
            ..camera
        };
        let a = serial(SERIAL, bench(fixture.root()));
        let c = plug("7-1", "7", "3", "Z9Y8X7W6V5", false);
        let c = serial("Z9Y8X7W6V5", discovered(C, "7-1", &c));
        std::fs::create_dir_all(root().join("dev")).unwrap();
        for (name, file, number) in [("video2", "null", "1:3"), ("video3", "zero", "1:5")] {
            let class = root().join("sys/class/video4linux").join(name);
            std::fs::write(class.join("dev"), format!("{number}\n")).unwrap();
            let file = Path::new("/dev").join(file);
            std::os::unix::fs::symlink(file, root().join("dev").join(name)).unwrap();
        }
        let engine = Arc::new(engine_with(&fixture, vec![a.clone(), c.clone()]));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams A");
        engine.force_known_good(params);
        discovery_lists(&engine, vec![]);
        let own = [(A, "usb:5-1"), (C, "usb:7-1")].map(|(id, port)| (id.into(), port.into()));
        assert_eq!(behind(&engine), own, "{step}: libuvc has both open");

        let rows = Arc::new(parking_lot::Mutex::new(Vec::new()));
        on_close(opened_ports().len() - 1, {
            let (engine, rows) = (Arc::clone(&engine), Arc::clone(&rows));
            move || {
                *rows.lock() = vec![released(&c, A), released(&a, C)];
                if !late {
                    discovery_lists(&engine, rows.lock().clone());
                }
            }
        });
        let switch = serde_json::json!({"pipeline": "usb_mjpeg"});
        let switch = engine.change_config(serde_json::from_value(switch).unwrap());
        let result = switch.await.expect("the switch runs");
        let phase = if fails {
            ConfigChangePhase::Reverted
        } else {
            ConfigChangePhase::Applied
        };
        assert_eq!(result.phase, phase, "{step}: {result:?}");
        assert_eq!(active_input(&engine).as_deref(), Some(A), "{step}");
        assert!(
            behind(&engine).contains(&own[0]),
            "{step}: {:?}",
            behind(&engine)
        );
        let stored = engine.known_good.lock().confirmed().unwrap().input_id;
        let intended = engine
            .inner
            .lock()
            .intent
            .intended
            .clone()
            .unwrap()
            .input_id;
        assert_eq!(
            [stored, intended],
            [Some(A.into()), Some(A.into())],
            "{step}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            discovery_lists(&engine, rows.lock().clone());
            engine.capture_rebind_tick();
            if behind(&engine) == own {
                break;
            }
            assert!(Instant::now() < deadline, "{step}: {:?}", behind(&engine));
        }
        // The cameras libuvc has open again have no node. Only a camera on MJPEG does.
        let on_nodes = rows.lock().split_off(if fails { 2 } else { 1 });
        discovery_lists(&engine, on_nodes);
        engine.capture_rebind_tick();
        assert_eq!(behind(&engine), own, "{step}");
        let mut cameras = listed(&engine);
        cameras.sort();
        assert_eq!(cameras, [A, C], "{step}");
        assert_eq!(active_input(&engine).as_deref(), Some(A), "{step}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A stream of A, with C as its backup. C was plugged in again and got A's number, and keeps
/// the ID it had.
async fn c_on_as_number(fixture: &Fixture) -> Arc<Engine> {
    let engine = streaming(fixture, None, true).await;
    unplug_c();
    stops_sending(&engine, C);
    discovery_lists(&engine, vec![]);
    settle(&engine);
    plugged_in(&engine, [None, Some((Some(A), "7-1"))]);
    settle(&engine);
    discovery_lists(&engine, vec![]);
    let own = [(A, "usb:5-1"), (C, "usb:7-1")].map(|(id, port)| (id.into(), port.into()));
    assert_eq!(behind(&engine), own);
    engine
}

/// A third camera gets the number that is C's ID. It reports the serial of one of the two, or
/// nothing that tells it from any other. `list-devices` names it all the same, and that name
/// picks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_camera_on_the_id_of_another_is_listed_whatever_it_reports() {
    if !in_own_process(
        module_path!(),
        "a_third_camera_on_the_id_of_another_is_listed_whatever_it_reports",
    ) {
        return;
    }
    for (case, usb, serial) in [
        ("a twin of A", SERIAL, Some("UVC_Camera_video2")),
        ("a twin of C", "Z9Y8X7W6V5", Some("UVC_Camera_video3")),
        ("no identity", "K1L2M3N4O5", None),
    ] {
        let fixture = Fixture::new();
        let engine = c_on_as_number(&fixture).await;
        let interface = plug("8-1", "8", "6", usb, false);
        let mut third = discovered(C, "8-1", &interface);
        third.serial = serial.map(String::from);
        if serial.is_none() {
            third.platform_hints.vendor_id = None;
            third.platform_hints.product_id = None;
        }
        discovery_lists(&engine, vec![third.clone()]);
        let mut ports: Vec<_> = rows(&engine)
            .into_iter()
            .map(|row| row.1.unwrap())
            .collect();
        ports.sort();
        assert_eq!(ports, ["usb:5-1", "usb:7-1", "usb:8-1"], "{case}");
        let id = name_at(&engine, "8-1").unwrap();
        assert!(![A, C].contains(&id.as_str()), "{case}");
        settle(&engine);
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");

        let pick = serde_json::json!({"input_id": id});
        let change = engine.change_config(serde_json::from_value(pick).unwrap());
        let result = change.await.expect("the Apply runs");
        assert_eq!(
            on_air(&engine),
            (id.clone(), "8-1".into()),
            "{case}: {result:?}"
        );
        let (rows, _) = engine.returning_cameras(vec![third]);
        let rows: Vec<_> = rows.into_iter().map(|row| row.id).collect();
        assert_eq!(rows, [id], "{case}: a recovery pass knows it");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// C is plugged into another port so quickly that the stream has not lost it yet, and gets the
/// number that is its own ID. It is one camera, not C and a twin of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_replugged_before_it_is_lost_is_listed_once() {
    if !in_own_process(
        module_path!(),
        "a_camera_replugged_before_it_is_lost_is_listed_once",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = c_on_as_number(&fixture).await;
    unplug_c();
    let interface = plug("8-1", "8", "6", "Z9Y8X7W6V5", false);
    let replugged = DiscoveredDevice {
        serial: Some("UVC_Camera_video3".into()),
        ..discovered(C, "8-1", &interface)
    };
    discovery_lists(&engine, vec![replugged]);
    let mut cameras = listed(&engine);
    cameras.sort();
    assert_eq!(cameras, [A, C]);
    engine.stop(None).await.expect("the stream stops");
}

/// One USB device can have two camera inputs, each with a node. The engine has one open, and
/// discovery still lists the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_other_input_of_a_live_camera_stays_listed() {
    if !in_own_process(
        module_path!(),
        "the_other_input_of_a_live_camera_stays_listed",
    ) {
        return;
    }
    for passthrough in [None, Some("on")] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, passthrough, false).await;
        discovery_lists(&engine, vec![back("/dev/video5", "5-1")]);
        let mut cameras = listed(&engine);
        cameras.sort();
        assert_eq!(cameras, [A, "/dev/video5"], "{passthrough:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The camera at 8-1 that got A's number: a new one, a twin of A, or one that reports nothing
/// that tells it from any other.
pub(super) fn newcomer(kind: &str) -> DiscoveredDevice {
    let mut camera = taker(&["video/x-h264", "video/x-h265"]);
    match kind {
        "a new camera" => {}
        "a twin of A" => {
            camera = discovered(A, T, &plug(T, "8", "6", SERIAL, false));
            camera.serial = Some("UVC_Camera_video2".into());
        }
        _ => {
            camera.serial = None;
            camera.platform_hints.vendor_id = None;
            camera.platform_hints.product_id = None;
        }
    }
    camera
}

/// The name `list-devices` has for the camera at `port`.
fn name_at(engine: &Engine, port: &str) -> Option<String> {
    let mut rows = rows(engine).into_iter();
    let row =
        rows.find(|row| row.1.as_deref().and_then(|usb| usb.strip_prefix("usb:")) == Some(port));
    row.map(|row| row.0)
}

/// A is on air when another camera is plugged in and gets its free number. Both are listed all
/// the time, also while a change has closed A. A change makes the other one a backup under its
/// listed name, unless A is passed through, and that name picks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_gets_the_live_ones_number_is_listed_beside_it() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_gets_the_live_ones_number_is_listed_beside_it",
    ) {
        return;
    }
    for passthrough in [None, Some("on")] {
        for kind in ["a new camera", "a twin of A", "no identity"] {
            let case = format!("{kind}, passthrough {passthrough:?}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, passthrough, false).await;
            let other = newcomer(kind);
            discovery_lists(&engine, vec![other.clone()]);
            let both = |step: &str| {
                assert_eq!(
                    name_at(&engine, "5-1").as_deref(),
                    Some(A),
                    "{case}: {step}"
                );
                let other = name_at(&engine, T).unwrap_or_else(|| panic!("{case}: {step}"));
                assert!(other != A && listed(&engine).len() == 2, "{case}: {step}");
                other
            };
            let name = both("live");

            let closed = Arc::new(parking_lot::Mutex::new(Vec::new()));
            on_close(opened_ports().len() - 1, {
                let (engine, closed) = (Arc::clone(&engine), Arc::clone(&closed));
                move || *closed.lock() = listed(&engine)
            });
            rebuild(&engine, Change::Apply).await;
            let mut closed = std::mem::take(&mut *closed.lock());
            closed.sort();
            let mut expected = vec![A.to_string(), name.clone()];
            expected.sort();
            assert_eq!(closed, expected, "{case}: between two graphs");
            assert_eq!(both("after a change"), name, "{case}");
            let is_backup = opened_ports().contains(&Some(T));
            assert_eq!(is_backup, passthrough.is_none(), "{case}");
            // A change that names it, as its first or its second camera, finds it.
            for picked in [vec![], vec![name.clone()]] {
                engine.inner.lock().rebuild.picked.clone_from(&picked);
                let cameras = engine.build_cameras();
                let found = cameras.iter().any(|camera| camera.id == name);
                assert_eq!(found, is_backup || !picked.is_empty(), "{case}");
            }
            engine.inner.lock().rebuild.picked.clear();
            assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");

            let pick = serde_json::json!({"input_id": name});
            let change = engine.change_config(serde_json::from_value(pick).unwrap());
            let result = change.await.expect("the Apply runs");
            assert_eq!(
                on_air(&engine),
                (name.clone(), T.into()),
                "{case}: {result:?}"
            );
            if passthrough.is_none() {
                let (rows, _) = engine.returning_cameras(vec![other.clone()]);
                let rows: Vec<_> = rows.into_iter().map(|row| row.id).collect();
                let own = std::slice::from_ref(&name);
                assert_eq!(rows, own, "{case}: a recovery pass knows it");
            }
            // The next change closes it, and discovery has it back on A's number.
            discovery_lists(&engine, vec![]);
            let live = opened_ports().iter().rposition(|port| *port == Some(T));
            on_close(live.unwrap(), {
                let engine = Arc::clone(&engine);
                move || discovery_lists(&engine, vec![other])
            });
            rebuild(&engine, Change::Apply).await;
            assert_eq!(
                on_air(&engine),
                (name.clone(), T.into()),
                "{case}: after a change"
            );
            assert_eq!(name_at(&engine, T), Some(name), "{case}: after a change");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The backup is unplugged, and a camera of its model with another serial is plugged into its port.
/// That one has the number of the camera on air, not of the backup, so it takes no place. The
/// backup goes back to its own, at another port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_serial_in_the_port_of_a_lost_camera_is_another_camera() {
    if !in_own_process(
        module_path!(),
        "another_serial_in_the_port_of_a_lost_camera_is_another_camera",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    discovery_lists(&engine, vec![]);
    unplug_c();
    stops_sending(&engine, C);
    settle(&engine);
    assert_eq!(waiting(&engine).0, [C]);
    let other = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered(A, "7-1", &plug("7-1", "7", "9", "K1L2M3N4O5", false))
    };
    discovery_lists(&engine, vec![other.clone()]);
    settle(&engine);
    let ports = || {
        let open = super::number_taken::open_cameras(&engine).into_iter();
        open.filter_map(|(_, port)| port).collect::<Vec<_>>()
    };
    assert_eq!(ports(), ["usb:5-1"]);
    assert_eq!(waiting(&engine).0, [C]);
    let backup = DiscoveredDevice {
        serial: Some("UVC_Camera_video3".into()),
        ..discovered(
            "/dev/video5",
            "9-1",
            &plug("9-1", "9", "9", "Z9Y8X7W6V5", false),
        )
    };
    discovery_lists(&engine, vec![other, backup]);
    settle(&engine);
    assert_eq!(ports(), ["usb:5-1", "usb:9-1"]);
    assert!(waiting(&engine).0.is_empty());
    engine.stop(None).await.expect("the stream stops");
}

/// Both cameras are lost, and A's close never ends. They come back on each other's numbers. C
/// is another camera than the one that is still closing, and goes on air. A waits until its
/// close has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_that_hangs_keeps_out_its_own_camera_only() {
    if !in_own_process(
        module_path!(),
        "a_close_that_hangs_keeps_out_its_own_camera_only",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    discovery_lists(&engine, vec![]);
    let (end, hangs) = std::sync::mpsc::channel::<()>();
    let live = opened_ports().iter().rposition(|port| *port == Some("5-1"));
    on_close(live.unwrap(), move || {
        let _ = hangs.recv();
    });
    for camera in [A, C] {
        let source = {
            let inner = engine.inner.lock();
            let legs = &inner.session.as_ref().unwrap().legs;
            let leg = legs.iter().find(|leg| leg.id == camera);
            leg.expect("a live leg").elements[0].clone()
        };
        // With the owner that closes on its own thread, as in production.
        CaptureErrorRouter::live(Arc::clone(&engine.inner))
            .with_kept(Arc::clone(&engine.kept_capture))
            .route(Some(source.upcast_ref()), "unplugged");
    }
    // Both legs are gone from the graph once no picture is under way in them.
    let leaving = || {
        let inner = engine.inner.lock();
        let removals = &inner.session.as_ref().unwrap().picture.removals;
        [A, C].iter().any(|camera| removals.holds(camera))
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while leaving() {
        assert!(Instant::now() < deadline, "the legs leave the graph");
        recovery_pass(&engine);
    }
    let closing = engine.kept_capture.unconfirmed();
    assert_eq!(closing.len(), 1, "A is closing: {closing:?}");

    plugged_in(&engine, [Some((Some(C), "5-1")), Some((Some(A), "7-1"))]);
    let opens = opened_ports().len();
    settle(&engine);
    let opened = opened_ports().split_off(opens);
    assert!(
        !opened.contains(&Some("5-1")),
        "A is still closing: {opened:?}"
    );
    assert_eq!(on_air(&engine).1, "7-1", "C is free");

    end.send(()).unwrap();
    engine.kept_capture.workers_finished();
    settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1", "A is back, as the pick");
    engine.stop(None).await.expect("the stream stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_discarded_rejoin_keeps_its_identity_across_stop_and_start() {
    if !in_own_process(
        module_path!(),
        "a_discarded_rejoin_keeps_its_identity_across_stop_and_start",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = standing_by(&fixture).await;
    let _clock = rebind_clock(&engine);
    let probe = opened_ports().len();
    let (end, hangs) = std::sync::mpsc::channel::<()>();
    on_close(probe, move || {
        BUS.lock().as_mut().unwrap().silence_next_decoder = true;
        on_close(probe + 1, move || {
            let _ = hangs.recv();
        });
    });
    recovery_pass(&engine);
    assert_eq!(opened_ports()[probe..], [Some("5-1"); 2]);
    assert_eq!(waiting(&engine).1, [Some(CaptureCause::NoSignal)]);
    engine.stop(None).await.expect("Stop leaves A closing");
    assert!(engine.watchdog_healthy_at(engine.now_ms() + 26_000));

    // A takes C's number; the other camera now has A's old number.
    plugged_in(&engine, [Some((Some(C), "5-1")), Some((Some(A), "7-1"))]);
    let back = engine.device_registry_guard().get(C).unwrap().clone();
    let other = engine.device_registry_guard().get(A).unwrap().clone();
    assert!(engine.camera_held(&back));
    assert!(!engine.camera_held(&other));
    discovery_lists(&engine, vec![other]);
    let opens = opened_ports().len();
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine
        .start(params)
        .await
        .expect("Start streams C immediately");
    assert_eq!(on_air(&engine).1, "7-1");
    assert!(!opened_ports()[opens..].contains(&Some("5-1")));
    assert!(engine.camera_held(&back));
    end.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(!engine.camera_held(&back));
    engine.stop(None).await.unwrap();
}
