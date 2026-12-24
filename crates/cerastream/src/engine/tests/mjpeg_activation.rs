use super::super::orientation_preview::{isolated, AT_PROGRAM_OPEN, PROGRAM_OPEN, RAW};
use super::*;
use crate::engine::capture_video_devices;
use std::fs::File;

fn node() -> PathBuf {
    root().join("dev/video2")
}

fn same_camera() -> File {
    File::open(node()).unwrap()
}

fn replacement() -> File {
    replace_a_by_twin();
    same_camera()
}

fn different_descriptor() -> File {
    File::open("/dev/zero").unwrap()
}

fn redirected_node() -> File {
    std::fs::remove_file(node()).unwrap();
    std::os::unix::fs::symlink("/dev/zero", node()).unwrap();
    same_camera()
}

fn reregistered_node() -> File {
    let class = root().join("sys/class/video4linux/video2");
    std::fs::rename(&class, class.with_file_name("old")).unwrap();
    std::fs::create_dir(&class).unwrap();
    std::fs::write(class.join("dev"), "1:3\n").unwrap();
    same_camera()
}

enum Listing {
    Listed,
    Late,
    Unverified,
    NonUsb,
}

async fn activate(open: fn() -> File, listing: Listing, accepted: bool) {
    let fixture = Fixture::new();
    let mut camera = bench(fixture.root());
    if matches!(listing, Listing::Unverified) {
        camera.usb_attachment = None;
    }
    if matches!(listing, Listing::NonUsb) {
        std::fs::remove_file(root().join("sys/class/video4linux/video2/device")).unwrap();
        camera.usb_attachment = None;
        camera.physical_group_id = None;
        camera.platform_hints = Default::default();
    }
    let late = matches!(listing, Listing::Late);
    std::fs::create_dir_all(root().join("dev")).unwrap();
    std::os::unix::fs::symlink("/dev/null", node()).unwrap();
    // The synthetic class entry names /dev/null (1:3), not /dev/zero (1:5).
    std::fs::write(root().join("sys/class/video4linux/video2/dev"), "1:3\n").unwrap();
    let listed = if late { vec![] } else { vec![camera.clone()] };
    let engine = Arc::new(engine_with(&fixture, listed));
    let (sent, mut payload) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().first_payload = Some(sent);
    *PROGRAM_OPEN.lock() = Some(open);
    let mut params = picked_params();
    params["pipeline"] = serde_json::json!("v4l_mjpeg");
    params["video_passthrough"] = serde_json::json!("off");
    let start = engine.start(serde_json::from_value(params).unwrap());
    tokio::pin!(start);
    if late {
        let (notify, waiting) = tokio::sync::oneshot::channel();
        *engine.listing_wait.lock() = Some(notify);
        tokio::select! {
            reply = &mut start => panic!("early Start: {reply:?}"),
            id = waiting => assert!(id.unwrap().is_none()),
        }
        *engine.device_registry_guard() = registry_with(camera);
    }
    let result = start.await;
    if result.is_ok() {
        engine.stop(None).await.unwrap();
    }
    assert!(
        PROGRAM_OPEN.lock().is_none(),
        "program never opened: {result:?}"
    );
    if accepted {
        assert_eq!(result.unwrap().state, StreamState::Streaming);
        assert!(payload.try_recv().unwrap() > 0);
    } else {
        assert_eq!(
            payload.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
            "{result:?}"
        );
        assert!(
            matches!(result, Err(EngineError::CaptureUnavailable { capture_causes, .. })
            if capture_causes == [CaptureCauseEntry { device: A.into(), cause: CaptureCause::SourceChanged }])
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listed_mjpeg_swap_at_program_open_never_sends() {
    if isolated() {
        activate(replacement, Listing::Listed, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_mjpeg_swap_at_program_open_never_sends() {
    if isolated() {
        activate(replacement, Listing::Late, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_sysfs_cannot_vouch_for_a_different_open_descriptor() {
    if isolated() {
        activate(different_descriptor, Listing::Listed, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_open_camera_streams() {
    if isolated() {
        activate(same_camera, Listing::Listed, true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_non_usb_mjpeg_node_still_streams() {
    if isolated() {
        activate(same_camera, Listing::NonUsb, true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_non_usb_device_number_is_not_the_same_registration() {
    if isolated() {
        activate(reregistered_node, Listing::NonUsb, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usb_camera_without_an_attachment_cannot_prove_the_open() {
    if isolated() {
        activate(same_camera, Listing::Unverified, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_path_and_descriptor_must_also_match_the_kernel_node() {
    if isolated() {
        activate(redirected_node, Listing::Listed, false).await;
    }
}

/// A and C send JPEG, each through its own node. `change` runs just before the
/// program, not its probe, opens the node of `at`.
fn pair(
    fixture: &Fixture,
    at: &'static str,
    change: fn(),
) -> (Arc<Engine>, tokio::sync::oneshot::Receiver<usize>) {
    let a = bench(fixture.root());
    let c = discovered(C, "7-1", &plug("7-1", "7", "3", "Z9Y8X7W6V5", false));
    std::fs::create_dir_all(root().join("dev")).unwrap();
    for (name, file, number) in [("video2", "null", "1:3"), ("video3", "zero", "1:5")] {
        std::os::unix::fs::symlink(Path::new("/dev").join(file), root().join("dev").join(name))
            .unwrap();
        let class = root().join("sys/class/video4linux").join(name);
        std::fs::write(class.join("dev"), format!("{number}\n")).unwrap();
    }
    let jpeg = vec![CapsEntry::new("image/jpeg")
        .dims(1920, 1080)
        .framerate("30/1")];
    let cameras = [a, c].map(|camera| {
        camera
            .with_caps(CapsSummary::from_entries(&jpeg))
            .with_caps_entries(jpeg.clone())
    });
    let engine = Arc::new(engine_with(fixture, cameras.into()));
    let (sent, payload) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().first_payload = Some(sent);
    *AT_PROGRAM_OPEN.lock() = Some((at, change));
    (engine, payload)
}

/// Another unit of C's model at its port, address and node: a new device object.
fn replace_c() {
    let usb7 = root().join("sys/devices/usb7");
    std::fs::rename(usb7.join("7-1"), usb7.join("old")).unwrap();
    std::fs::create_dir_all(usb7.join("7-1/7-1:1.0")).unwrap();
    for name in ["idVendor", "idProduct", "serial", "busnum", "devnum"] {
        std::fs::copy(usb7.join("old").join(name), usb7.join("7-1").join(name)).unwrap();
    }
}

fn remove_c() {
    unplug_c();
    std::fs::remove_file(root().join("dev/video3")).unwrap();
    std::fs::remove_dir_all(root().join("sys/class/video4linux/video3")).unwrap();
}

/// The stream runs on `on_air`; the `changed` camera has no leg, so nothing can show
/// or switch to it, and comes back once discovery lists it again.
async fn streams_without(
    engine: &Engine,
    payload: tokio::sync::oneshot::Receiver<usize>,
    started: Result<cerastream_ipc::messages::StartResult, EngineError>,
    on_air: &str,
    changed: &str,
) {
    assert!(AT_PROGRAM_OPEN.lock().is_none(), "never opened {changed}");
    assert_eq!(started.unwrap().state, StreamState::Streaming);
    assert_eq!(active_input(engine).as_deref(), Some(on_air));
    let refused = (
        vec![changed.to_string()],
        vec![Some(CaptureCause::SourceChanged)],
    );
    assert_eq!(waiting(engine), refused);
    let legs = |engine: &Engine| {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        legs.iter()
            .filter(|leg| leg.is_capture)
            .map(|leg| leg.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(legs(engine), [on_air]);
    let sent = tokio::time::timeout(Duration::from_secs(3), payload).await;
    assert!(sent.unwrap().unwrap() > 0);
}

async fn swapped_spare(change: fn()) {
    let fixture = Fixture::new();
    let (engine, payload) = pair(&fixture, C, change);
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("off"));
    params.pipeline = "v4l_mjpeg".into();
    params.input_id = Some(A.into());
    let started = engine.start(params).await;
    streams_without(&engine, payload, started, A, C).await;
    if root().join("dev/video3").exists() {
        let mut rows: Vec<_> = capture_video_devices(&engine.device_registry_guard());
        for row in &mut rows {
            row.usb_attachment = UsbAttachment::for_node(&root(), row);
        }
        *engine.device_registry_guard() = registry_with_devices(rows);
        rebind_clock(&engine);
        engine.capture_rebind_tick();
        assert_eq!(waiting(&engine), (vec![], vec![]), "C rejoined");
        assert_eq!(active_input(&engine).as_deref(), Some(A));
    }
    engine.stop(None).await.unwrap();
    engine
        .teardown_bounded(Duration::from_secs(10))
        .await
        .expect("both cameras close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spare_swapped_at_program_open_never_stops_the_pick() {
    if isolated() {
        swapped_spare(replace_c).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spare_removed_at_program_open_never_stops_the_pick() {
    if isolated() {
        swapped_spare(remove_c).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_start_leaves_its_swapped_camera_for_the_other() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, payload) = pair(&fixture, A, replace_a_by_twin);
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("off"));
        params.pipeline = "v4l_mjpeg".into();
        params.input_id = None;
        let started = engine.start(params).await;
        streams_without(&engine, payload, started, C, A).await;
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_whose_camera_is_swapped_falls_back_without_showing_it() {
    if isolated() {
        let fixture = Fixture::new();
        let (engine, payload) = pair(&fixture, A, replace_a_by_twin);
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("off"));
        params.pipeline = "v4l_mjpeg".into();
        params.input_id = Some(A.into());
        engine.inner.lock().change_in_flight = true;
        let rebuilt = engine
            .start_locked(params, StartOrigin::Internal, None)
            .await;
        engine.inner.lock().change_in_flight = false;
        streams_without(&engine, payload, rebuilt, C, A).await;
        engine.retire_session();
        engine
            .teardown_bounded(Duration::from_secs(10))
            .await
            .expect("both cameras close");
    }
}

/// A USB capture stick sends raw pictures through the same kind of node.
async fn capture_stick(swapped: bool) {
    let fixture = Fixture::new();
    let (engine, mut payload) = pair(&fixture, A, || {});
    RAW.store(true, Ordering::SeqCst);
    let device = root().join("sys/devices/usb5/5-1");
    std::fs::write(device.join("idVendor"), "0fd9\n").unwrap();
    std::fs::write(device.join("idProduct"), "0066\n").unwrap();
    let raw = vec![CapsEntry::new("video/x-raw")
        .dims(1920, 1080)
        .framerate("30/1")];
    let mut stick = engine.device_registry_guard().get(A).unwrap().clone();
    stick.display_name = "Cam Link 4K".into();
    stick.platform_hints.vendor_id = Some("0fd9".into());
    stick.platform_hints.product_id = Some("0066".into());
    let stick = stick
        .with_caps(CapsSummary::from_entries(&raw))
        .with_caps_entries(raw);
    *engine.device_registry_guard() = registry_with(stick);
    if swapped {
        *AT_PROGRAM_OPEN.lock() = Some((A, || {
            replace_a_by_twin();
            let twin = root().join("sys/devices/usb5/5-1");
            std::fs::write(twin.join("idVendor"), "0fd9\n").unwrap();
            std::fs::write(twin.join("idProduct"), "0066\n").unwrap();
        }));
    }
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("off"));
    params.pipeline = "camlink".into();
    params.input_id = Some(A.into());
    let started = engine.start(params).await;
    if started.is_ok() {
        engine.stop(None).await.unwrap();
    }
    assert!(AT_PROGRAM_OPEN.lock().is_none(), "{started:?}");
    if swapped {
        assert!(
            matches!(&started, Err(EngineError::CaptureUnavailable { capture_causes, .. })
            if *capture_causes == [CaptureCauseEntry { device: A.into(), cause: CaptureCause::SourceChanged }]),
            "{started:?}"
        );
        assert_eq!(
            payload.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
    } else {
        assert_eq!(started.unwrap().state, StreamState::Streaming);
        assert!(payload.try_recv().unwrap() > 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_stick_streams_from_its_own_node() {
    if isolated() {
        capture_stick(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_stick_swapped_at_program_open_never_sends() {
    if isolated() {
        capture_stick(true).await;
    }
}
