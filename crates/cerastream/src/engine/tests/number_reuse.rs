//! While the engine has a USB camera open, its node is gone and its number is free. Another
//! camera plugged in then can get that number. `list-devices` describes that one with its
//! own USB port and formats, never with those of the camera the engine has open.

use super::change_presence::discovery_lists;
use super::*;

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
            // A rejoin opens A, and its leg gets no picture. A pass opens nothing while the
            // last frame of A's old leg is still on its way out, so the next one does.
            let probe = opened_ports().len();
            on_close(probe, || {
                BUS.lock().as_mut().unwrap().silence_next_decoder = true;
            });
            let due = Instant::now() + Duration::from_secs(10);
            while opened_ports().len() == probe {
                assert!(Instant::now() < due, "A is tried again");
                engine.capture_rebind_tick();
            }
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
