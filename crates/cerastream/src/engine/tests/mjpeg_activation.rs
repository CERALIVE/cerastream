use super::super::orientation_preview::{isolated, PROGRAM_OPEN};
use super::*;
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
