//! While the engine has a USB camera open, its node is gone and its number is free. Another
//! camera plugged in then can get that number. `list-devices` describes that one with its
//! own USB port and formats, never with those of the camera the engine has open.

use super::super::orientation_preview::Mjpeg;
use super::change_presence::{discovery_lists, listed};
use super::*;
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
        assert_eq!(rows(&engine), [a], "live={live}: A, which discovery misses");

        discovery_lists(&engine, vec![other_camera_on_a()]);
        let other = (
            A.into(),
            Some("usb:7-1".into()),
            vec!["video/x-h265".into()],
        );
        assert_eq!(rows(&engine), [other], "live={live}: the other camera");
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
fn behind(engine: &Engine) -> Vec<(String, String)> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let known = &session.rebind.as_ref().unwrap().known;
    let cameras = session.legs.iter().filter(|leg| leg.is_capture);
    let mut ports: Vec<_> = cameras
        .map(|leg| {
            let on_node = || UsbAttachment::for_node(&root(), &known[&leg.id]).unwrap();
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
