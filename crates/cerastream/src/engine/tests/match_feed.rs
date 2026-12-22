use super::*;
use cerastream_ipc::messages::{ConfigChangePhase, PictureShape};
use serde_json::json;
use std::sync::mpsc;
use tokio::time::timeout;

#[path = "match_overlap.rs"]
mod overlap;

#[path = "match_deadline.rs"]
mod deadline;

const LIMIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orientation_measures_the_recorded_portrait_tuple() {
    use crate::engine::{
        capture::orientation::ExactMode,
        output_size::measure::{Input, Probe},
    };
    if !in_own_process("match_feed::orientation_measures_the_recorded_portrait_tuple") {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut params) = camera(
        &fixture,
        "width=1080,height=1920,pixel-aspect-ratio=1/1",
        "x264enc",
    );
    params.resolution = Some("1920x1080".into());
    let mode = ExactMode {
        size: (1080, 1920),
        rate: (30, 1),
    };
    let input = Input {
        kind: uvc_h264(),
        exact: Some(mode),
        camera: None,
    };
    let feed = Probe::new().run(&engine, input, || false).await.unwrap();
    engine.lock_picture(&mut params, feed).unwrap();
    assert_eq!(params.locked_size.as_deref(), Some("1080x1920"));
    let request = CAMERA.lock().as_ref().unwrap().request.clone().unwrap();
    assert_eq!(
        crate::engine::probe::caps_mode(&request),
        Some((1080, 1920, 30.0))
    );
}
static OPENS: AtomicUsize = AtomicUsize::new(0);
static MUTE: AtomicBool = AtomicBool::new(false);
struct Block {
    step: gst::StateChange,
    reached: tokio::sync::oneshot::Sender<()>,
    resume: mpsc::Receiver<()>,
}
static BLOCK: parking_lot::Mutex<Option<Block>> = parking_lot::Mutex::new(None);

pub(super) fn observe(step: gst::StateChange) {
    if step == gst::StateChange::ReadyToPaused {
        OPENS.fetch_add(1, Ordering::SeqCst);
    }
    let gate = BLOCK.lock().take_if(|gate| gate.step == step);
    if let Some(gate) = gate {
        gate.reached.send(()).unwrap();
        gate.resume.recv_timeout(LIMIT * 3).unwrap();
    }
}

fn block(step: gst::StateChange) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (reached, seen) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    *BLOCK.lock() = Some(Block {
        step,
        reached,
        resume,
    });
    (seen, release)
}

pub(super) fn silence(pad: &gst::GhostPad) {
    if MUTE.load(Ordering::SeqCst) {
        pad.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_a_reader_waiting_for_a_picture() {
    if !in_own_process("match_feed::stop_interrupts_a_reader_waiting_for_a_picture") {
        return;
    }
    let fixture = Fixture::new();
    let (engine, params) = camera(&fixture, "width=320,height=240", "x264enc");
    MUTE.store(true, Ordering::SeqCst);
    let (seen, release) = block(gst::StateChange::PausedToPlaying);
    let launch = Arc::clone(&engine);
    let mut start = tokio::spawn(async move { launch.start(params).await });
    tokio::select! {
        result = &mut start => panic!("no reader: {result:?}"),
        result = timeout(LIMIT, seen) => result.unwrap().unwrap(),
    }
    release.send(()).unwrap();
    timeout(Duration::from_millis(900), engine.stop(None))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start.await.unwrap(),
        Err(EngineError::StartCancelled)
    ));
    assert!(engine.inner.lock().vacant());
}

fn camera(
    fixture: &Fixture,
    dimensions: &str,
    encoder: &'static str,
) -> (Arc<Engine>, StartParams) {
    let engine = two_cameras(fixture, "rear", 10, true);
    let device = DiscoveredDevice {
        id: "rear".into(),
        path: None,
        ..dual_codec_device()
    };
    *engine.device_registry_guard() = registry_with_devices(vec![device]);
    let mut stand = CAMERA.lock();
    let source = stand.as_mut().unwrap();
    let media = if encoder == "x265enc" {
        "video/x-h265"
    } else {
        "video/x-h264"
    };
    let frames = source.keyframe_every;
    source.recorded = Some(record(
        &format!(
            "video/x-raw,format=I420,framerate=30/1,{dimensions} ! {encoder} \
             tune=zerolatency speed-preset=ultrafast key-int-max={frames} \
             option-string=\"scenecut=0\" ! {media},stream-format=byte-stream,alignment=au"
        ),
        usize::try_from(frames).unwrap(),
    ));
    let mut params = start_params(Some("rear"));
    params.picture_shape = Some(PictureShape::MatchFeed);
    params.video_passthrough = Some(VideoPassthrough::Off);
    if encoder == "x265enc" {
        params.input_mode = Some(CaptureDeviceKind::UvcH265);
    }
    (Arc::new(engine), params)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_unheld_camera_cannot_replace_a_newer_apply() {
    if !in_own_process("match_feed::a_late_unheld_camera_cannot_replace_a_newer_apply") {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _) = camera(&fixture, "width=320,height=240", "x264enc");
    engine.start(race_start_params()).await.unwrap();
    let (seen, release) = block(gst::StateChange::PausedToReady);
    let apply = |delta| engine.change_config(serde_json::from_value(delta).unwrap());
    let old =
        apply(json!({"pipeline":"libuvch264","input_id":"rear","picture_shape":"match-feed"}));
    tokio::pin!(old);
    tokio::select! {
        result = &mut old => panic!("no measurement: {result:?}"),
        result = timeout(LIMIT, seen) => result.unwrap().unwrap(),
    }
    assert!(!engine.inner.lock().change_in_flight);
    let new = apply(json!({"picture_shape":"vertical","resolution":"1280x720"}));
    tokio::pin!(new);
    tokio::select! {
        result = &mut new => panic!("replacement crossed an unconfirmed close: {result:?}"),
        result = timeout(LIMIT, async {
            while !engine.inner.lock().change_in_flight {
                tokio::task::yield_now().await;
            }
        }) => result.unwrap(),
    }
    release.send(()).unwrap();
    let (old, new) = tokio::join!(old, new);
    let actual = started(&engine);
    engine.stop(None).await.unwrap();
    assert!(matches!(old, Err(EngineError::NotStreaming)), "{old:?}");
    assert_eq!(new.unwrap().phase, ConfigChangePhase::Applied);
    assert_eq!(actual.resolution, "720x1280");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measures_before_scaling_and_never_opens_a_held_input() {
    if !in_own_process("match_feed::measures_before_scaling_and_never_opens_a_held_input") {
        return;
    }
    for (w, h, par, encoder, expected) in [
        (1440, 1080, "1/1", "x264enc", "1440x1080"),
        (1080, 1920, "1/1", "x264enc", "1080x1920"),
        (1440, 1080, "4/3", "x264enc", "1920x1080"),
        (1440, 1080, "4/3", "x265enc", "1920x1080"),
        (840, 360, "1/1", "x264enc", "1920x822"),
    ] {
        let fixture = Fixture::new();
        let (engine, params) = camera(
            &fixture,
            &format!("width={w},height={h},pixel-aspect-ratio={par}"),
            encoder,
        );
        let result = engine.start(params).await.unwrap();
        assert_eq!(result.locked_size.as_deref(), Some(expected));
        assert_eq!(started(&engine).resolution, expected);
        let delta = |shape| serde_json::from_value(json!({"picture_shape":shape})).unwrap();
        let wide = engine.change_config(delta("widescreen")).await.unwrap();
        assert_eq!(wide.locked_size.as_deref(), Some("1920x1080"));
        let opens = OPENS.load(Ordering::SeqCst);
        let applied = engine.change_config(delta("match-feed")).await.unwrap();
        let after = started(&engine);
        engine.stop(None).await.unwrap();
        assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
        assert_eq!(applied.locked_size.as_deref(), Some(expected));
        assert_eq!(after.resolution, expected);
        assert_eq!(
            OPENS.load(Ordering::SeqCst) - opens,
            2,
            "readiness and live only"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_selected_picture_is_not_replaced_by_a_backup() {
    if !in_own_process("match_feed::a_missing_selected_picture_is_not_replaced_by_a_backup") {
        return;
    }
    let fixture = Fixture::new();
    let engine = two_cameras(&fixture, "rear", 10, true);
    CAMERA.lock().as_mut().unwrap().gone = true;
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        if id == "front" {
            return realize_fake_playable(pipeline, switch, id, index).map(Some);
        }
        Ok(None)
    }));
    let mut params = start_params(Some("rear"));
    params.picture_shape = Some(PictureShape::MatchFeed);
    let error = timeout(LIMIT, engine.start(params))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.rpc_data(),
        Some(json!({"reason":"no-picture-to-match"})),
        "{error:?}"
    );
    assert!(engine.inner.lock().vacant());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wedged_native_start_and_close_keep_the_camera_until_release() {
    if !in_own_process("match_feed::wedged_native_start_and_close_keep_the_camera_until_release") {
        return;
    }
    for step in [
        gst::StateChange::ReadyToPaused,
        gst::StateChange::PausedToReady,
    ] {
        let fixture = Fixture::new();
        let (engine, params) = camera(&fixture, "width=320,height=240", "x264enc");
        let (seen, release) = block(step);
        let start = engine.start(params.clone());
        tokio::pin!(start);
        tokio::select! {
            result = &mut start => panic!("reader never entered {step:?}: {result:?}"),
            result = timeout(LIMIT, seen) => result.unwrap().unwrap(),
        }
        let error = timeout(LIMIT, start).await.unwrap().unwrap_err();
        let held = engine.inner.lock().retiring.is_some();
        let before = OPENS.load(Ordering::SeqCst);
        let next = timeout(Duration::from_millis(500), engine.start(params)).await;
        release.send(()).unwrap();
        timeout(LIMIT, engine.await_session_retirement())
            .await
            .unwrap();
        assert_eq!(
            error.rpc_data(),
            Some(json!({"reason":"no-picture-to-match"}))
        );
        assert!(held);
        assert!(matches!(next, Ok(Err(EngineError::AlreadyStreaming))));
        assert_eq!(OPENS.load(Ordering::SeqCst), before);
        assert!(engine.inner.lock().vacant());
    }
}
