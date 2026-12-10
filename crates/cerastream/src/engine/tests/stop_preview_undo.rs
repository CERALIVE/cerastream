use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
use cerastream_core::preview::{IdlePreviewPipeline, LegControl};
use gstreamer_app::AppSink;

use crate::engine::preview_leg::IdleBuildOutcome;

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn first_discard_after_release_restores_saved_geometry_and_idle_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("capture-geometry.json");
    let saved = || -> Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
    let accepted = json!({"resolution":"852x480","framerate":30.0});
    std::fs::write(&path, accepted.to_string()).unwrap();

    gst::init().unwrap();
    let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
    Arc::get_mut(&mut engine.preview_leg)
        .unwrap()
        .use_geometry_file(path.clone());
    let samples = observe_idle_samples(&engine);
    engine.preview_leg.activate(Some("fixture-camera"));
    assert_eq!(running_resolution(&samples), (852, 480));
    engine.set_test_session_factory(gated_factory(0, &[]).0);
    let engine = Arc::new(engine);
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    let stream = start_scoped(&mut operator).await;
    let applied = operator
        .call(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"unaccepted","resolution":"1280x720"}),
        )
        .await;
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    let stop = operator
        .call("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    assert_end(&view(&server).await, &stream, "released", "operator");
    assert_eq!(saved()["resolution"], "1280x720");
    assert_eq!(running_resolution(&samples), (1280, 720));
    drop(operator);

    let mut reconnected = Peer::connect(&server).await;
    let reply = reconnected
        .call(
            "stop",
            json!({"attempt_id":stream,"cause":"operator","discard_change":"unaccepted"}),
        )
        .await;

    let running = running_resolution(&samples);
    engine.preview_leg.deactivate();
    assert_eq!(reply["result"]["outcome"], "not_target", "{reply}");
    assert_eq!(reply["result"]["attempt_id"], stream, "{reply}");
    assert_eq!(
        saved(),
        accepted,
        "late discard did not restore saved geometry"
    );
    assert_eq!(
        running,
        (852, 480),
        "late discard did not refresh idle preview"
    );
}

fn observe_idle_samples(engine: &Engine) -> Arc<parking_lot::Mutex<Option<AppSink>>> {
    let samples = Arc::new(parking_lot::Mutex::new(None));
    let current_sink = Arc::clone(&samples);
    let geometry = engine.preview_leg.capture_geometry();
    engine.preview_leg.set_idle_builder(Box::new(move |_| {
        let (width, height) = geometry.current().resolution.unwrap().dims();
        let caps = format!("video/x-raw,format=I420,width={width},height={height},framerate=30/1");
        let mut spec = GraphSpec::new();
        let source = spec.push(ElementSpec::new("videotestsrc").prop("is-live", "true"));
        let filter = spec.push(ElementSpec::new("capsfilter").prop("caps", caps));
        let sink = spec.push(
            ElementSpec::new("appsink")
                .named("appsink", Role::ProgramSink)
                .prop("sync", "false")
                .prop("max-buffers", "1")
                .prop("drop", "true"),
        );
        spec.link(source, filter);
        spec.link(filter, sink);
        let idle = IdlePreviewPipeline::realize(&spec).unwrap();
        idle.play().unwrap();
        *current_sink.lock() = idle.sink();
        IdleBuildOutcome::Built(idle, None)
    }));
    samples
}

fn running_resolution(samples: &parking_lot::Mutex<Option<AppSink>>) -> (i32, i32) {
    let sink = samples.lock().clone().expect("running idle appsink");
    let sample = sink
        .try_pull_sample(gst::ClockTime::from_seconds(2))
        .expect("frame from running idle preview");
    assert!(sample.buffer().is_some());
    let caps = sample.caps().unwrap().structure(0).unwrap();
    (caps.get("width").unwrap(), caps.get("height").unwrap())
}
