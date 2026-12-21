use super::*;
use crate::engine::capture::capture_leg_spec;

fn fixture() -> (Engine, StartParams, DiscoveredDevice) {
    gst::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let device = camera("/dev/video7", &[("video/x-h264", 1920, 1080)]);
    discover(&engine, &[&device]);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        crate::engine::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    let mut params = start("libuvch264");
    params.input_id = Some(device.id.clone());
    params.resolution = Some("1920x1080".into());
    params.framerate = Some(30.0);
    params.video_passthrough = Some(VideoPassthrough::Off);
    (engine, params, device)
}

fn portrait(engine: &Engine, params: &StartParams) -> Result<Session, EngineError> {
    let mut resolved = resolve_session_encode(engine.platform, params)?;
    resolved.output.size = (1080, 1920);
    engine.build_resolved_session(
        params,
        resolved,
        crate::engine::capture_resilience::StartOrigin::Operator,
    )
}

#[test]
fn orientation_selects_exact_mjpeg_portrait_without_changing_the_program() {
    let (engine, mut params, _) = fixture();
    let device = camera(
        "/dev/video7",
        &[("image/jpeg", 1080, 1920), ("video/x-h264", 1920, 1080)],
    );
    discover(&engine, &[&device]);
    params.input_mode = Some(CaptureDeviceKind::Mjpeg);
    let mut wire = serde_json::to_value(params).unwrap();
    wire["source_orientation"] = serde_json::json!("portrait");
    let mut session = engine
        .build_session(&serde_json::from_value(wire).unwrap())
        .unwrap();
    let build = session.rebind.as_ref().unwrap().builds[&device.id].leg_build();
    let spec = capture_leg_spec(&build, &device).unwrap();
    let output = session.encode_resolution.clone();
    session.pipeline.set_state(gst::State::Null).unwrap();
    session.teardown();
    let src = spec.role_index(Role::VideoSource).unwrap();
    let filter = spec.links.iter().find(|link| link.from == src).unwrap().to;
    assert_eq!(
        spec.elements[filter].prop_value("caps"),
        Some("image/jpeg,width=1080,height=1920,framerate=30/1")
    );
    assert_eq!(output, "1920x1080");
}

#[test]
fn portrait_output_preserves_camera_caps_and_idle_geometry() {
    let (engine, params, device) = fixture();
    let mut session = portrait(&engine, &params).expect("camera build");
    let build = session.rebind.as_ref().unwrap().builds[&device.id].leg_build();
    let spec = capture_leg_spec(&build, &device).expect("camera leg");
    let program = program_leg_caps(&session);
    let reported = session.encode_resolution.clone();
    session.pipeline.set_state(gst::State::Null).unwrap();
    session.teardown();

    let source = spec.role_index(Role::VideoSource).expect("camera");
    assert_eq!(spec.elements[source].factory, "libuvch264src");
    let link = spec.links.iter().find(|link| link.from == source).unwrap();
    let filter = &spec.elements[link.to];
    assert_eq!(filter.factory, "capsfilter");
    assert_eq!(
        filter.prop_value("caps"),
        Some("video/x-h264,width=1920,height=1080,framerate=30/1")
    );
    assert_eq!(
        engine.preview_leg.capture_geometry().current(),
        resolve_overrides(&params).unwrap()
    );
    assert!(spec
        .elements
        .iter()
        .any(|element| element.prop_value("caps")
            == Some("video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=1080,height=1920,framerate=30/1")));
    assert_eq!(program.len(), 3);
    for caps in program {
        assert!(caps.contains("width=(int)1080, height=(int)1920"), "{caps}");
    }
    assert_eq!(reported, "1080x1920");
}

struct Refused;

impl Transport for Refused {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Err(TransportError::Connect(-1))
    }
    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        unreachable!("no connection")
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {}
}

#[tokio::test]
async fn failed_portrait_connection_persists_only_configured_capture() {
    let (mut engine, params, _) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("capture-geometry.json");
    Arc::get_mut(&mut engine.preview_leg)
        .unwrap()
        .use_geometry_file(path.clone());
    let engine = Arc::new(engine);
    let weak = Arc::downgrade(&engine);
    let request = params.clone();
    let output = Arc::new(std::sync::OnceLock::new());
    let built = Arc::clone(&output);
    engine.set_test_session_factory(Arc::new(move || {
        let mut session = portrait(&weak.upgrade().unwrap(), &request)?;
        built.set(session.encode_resolution.clone()).unwrap();
        session.transport = Arc::new(Refused);
        Ok(session)
    }));

    let error = engine.start(params.clone()).await.unwrap_err();
    assert!(
        matches!(error, EngineError::Internal(ref m) if m == &format!("transport connect: {}", TransportError::Connect(-1))),
        "{error:?}"
    );
    let mut fresh = SharedPreviewLeg::new();
    fresh.use_geometry_file(path);
    assert_eq!(
        fresh.capture_geometry().current(),
        resolve_overrides(&params).unwrap()
    );
    assert_eq!(output.get().unwrap(), "1080x1920");
}
