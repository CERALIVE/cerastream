use super::*;
use crate::engine::{
    capture::{capture_leg_spec, CaptureLegBuild},
    held_devices::leg_input_kind,
};
use cerastream_core::graph::Role;
use cerastream_core::sources::InputKind;
use cerastream_ipc::messages::{CaptureDeviceKind, ConfigChangePhase, PictureShape};

fn multiformat() -> DiscoveredDevice {
    let mut entries = camera("front").caps_entries;
    for media in ["video/x-h264", "video/x-h265"] {
        for fps in ["30/1", "25/1"] {
            entries.push(CapsEntry::new(media).dims(1280, 720).framerate(fps));
        }
    }
    DiscoveredDevice::video("front", "front")
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries)
}

async fn after_timeout(first: StartParams, delta: Value, expected: Option<CaptureDeviceKind>) {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["front", "rear"], false);
    let front = multiformat();
    *engine.device_registry_guard() = registry_with_devices(vec![front.clone(), camera("rear")]);
    *record.scene.lock() = Scene::Open;
    record.full_size.store(true, Ordering::SeqCst);
    engine.start(first).await.unwrap();
    record.confirm(&engine).await;
    *record.scene.lock() = Scene::NoRear;
    let trial = outcomes::edit(&engine).await;
    assert_eq!(trial.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(trial.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert_eq!(current(&engine).0, "front");
    *record.scene.lock() = Scene::Open;
    let pick = engine
        .change_config(serde_json::from_value(delta.clone()).unwrap())
        .await
        .unwrap();
    let (recipe, codec) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let codec = session.input_codec.lock().clone();
        (
            session.rebind.as_ref().unwrap().builds["front"].clone(),
            codec,
        )
    };
    let (active, running, accepted) = current(&engine);
    let good = engine.known_good_confirmed().unwrap();
    let encoded = *record.last().encoded.lock();
    engine.stop(None).await.unwrap();
    assert_eq!(pick.phase, ConfigChangePhase::Applied, "{delta}: {pick:?}");
    assert_eq!(active, "front");
    assert_eq!(
        accepted.input_id.as_deref(),
        Some(if delta.get("input_id").is_some() {
            "front"
        } else {
            "rear"
        })
    );
    let build = recipe.leg_build();
    let (overrides, _) = build.per_device(&front);
    let actual = CaptureLegBuild {
        overrides: &overrides,
        ..build
    };
    let kind = leg_input_kind(&actual, &front).unwrap();
    let (expected_codec, media) = match expected {
        Some(CaptureDeviceKind::UvcH265) => ("h265", "video/x-h265"),
        Some(CaptureDeviceKind::UvcH264) => ("h264", "video/x-h264"),
        None | Some(CaptureDeviceKind::Mjpeg) => ("mjpeg", "image/jpeg"),
        other => panic!("unexpected capture mode: {other:?}"),
    };
    let (actual_codec, resolution) = match &kind {
        InputKind::UvcH264 { resolution, .. } => ("h264", resolution),
        InputKind::UvcH265 { resolution, .. } => ("h265", resolution),
        InputKind::Mjpeg { resolution, .. } => ("mjpeg", resolution),
        other => panic!("unexpected source: {other:?}"),
    };
    assert_eq!(
        (actual_codec, codec.as_deref(), build.selected),
        (expected_codec, Some(expected_codec), Some("front")),
        "{delta}: kind={kind:?} running={:?} accepted={:?}",
        running.input_mode,
        accepted.input_mode
    );
    let size = if delta.get("resolution").is_some() {
        (1920, 1080)
    } else {
        (1280, 720)
    };
    let pixels = format!("{}x{}", size.0, size.1);
    let (w, h) = resolution.unwrap().dims();
    assert_eq!(format!("{w}x{h}"), pixels);
    let spec = capture_leg_spec(&actual, &front).unwrap();
    let source = spec.role_index(Role::VideoSource).unwrap();
    let filter = spec.links.iter().find(|l| l.from == source).unwrap().to;
    let expected_caps = format!("{media},width={},height={},framerate=30/1", size.0, size.1);
    assert_eq!(
        spec.elements[filter].prop_value("caps"),
        Some(expected_caps.as_str())
    );
    assert_eq!(encoded, Some((size.0, size.1, gst::Fraction::new(30, 1))));
    for settings in [running, accepted, good] {
        assert_eq!(settings.input_mode, expected);
        assert_eq!(settings.resolution.as_ref(), Some(&pixels));
        assert_eq!(settings.locked_size, pick.locked_size);
    }
    if delta.get("resolution").is_some() {
        assert_eq!(pick.locked_size.as_ref(), Some(&pixels));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_mjpeg_belongs_to_the_picked_camera_after_timeout() {
    after_timeout(
        params("none"),
        json!({"input_id":"front","input_mode":"mjpeg","framerate":30}),
        Some(CaptureDeviceKind::Mjpeg),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_h265_on_the_retained_backup_is_not_a_primary_preset() {
    after_timeout(
        params("none"),
        json!({"input_mode":"uvc_h265"}),
        Some(CaptureDeviceKind::UvcH265),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_h264_remains_bound_even_when_auto_would_choose_it() {
    after_timeout(
        params("none"),
        json!({"input_id":"front","input_mode":"uvc_h264"}),
        Some(CaptureDeviceKind::UvcH264),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_a_mode_uses_the_picked_cameras_pipeline_after_timeout() {
    let mut first = params("none");
    first.input_mode = Some(CaptureDeviceKind::Mjpeg);
    after_timeout(first, json!({"input_id":"front","input_mode":null}), None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_size_after_timeout_is_a_capture_request_not_just_an_output_lock() {
    let mut first = params("none");
    first.picture_shape = Some(PictureShape::Widescreen);
    after_timeout(
        first,
        json!({"input_id":"front","resolution":"1920x1080"}),
        None,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_camera_does_not_drop_an_explicit_mode_with_orientation() {
    let mut first = params("none");
    first.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Landscape);
    after_timeout(
        first,
        json!({"input_mode":"mjpeg"}),
        Some(CaptureDeviceKind::Mjpeg),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasserted_capture_pipeline_belongs_to_the_picked_camera_after_timeout() {
    after_timeout(
        params("none"),
        json!({"input_id":"front","pipeline":"v4l_mjpeg"}),
        None,
    )
    .await;
}
