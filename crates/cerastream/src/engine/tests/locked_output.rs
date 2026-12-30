use super::*;
use crate::engine::mic_routes::tests::Fixture;
use cerastream_ipc::messages::{ChangeConfigParams, ConfigChangePhase};
use serde_json::{json, Value};

fn start(shape: &str, size: Option<&str>) -> StartParams {
    serde_json::from_value(json!({
        "pipeline":"generic_test_pattern", "resolution":"1920x1080", "picture_shape":shape,
        "locked_size":size, "audio":{"mode":"none"},
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
        "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
    }))
    .unwrap()
}

#[test]
fn picture_shape_locked_output_is_not_the_camera_mode() {
    let mut params = start("vertical", Some("1080x1920"));
    params.resolution = Some("1280x720".into());
    let resolved = resolve_session_encode(HardwareKind::Generic, &params).unwrap();
    assert_eq!(resolved.requested.resolution, Some(Resolution::P720));
    assert_eq!(
        leg_output_caps(resolved.output, HardwareKind::Generic),
        "video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=1080,height=1920,framerate=30/1"
    );
}

#[test]
fn a_picture_shrinks_only_into_a_size_of_its_own_shape() {
    let (wide, tall) = ((1920, 1080), (1080, 1920));
    for (canvas, size, fills) in [
        (wide, wide, true),
        (wide, (1280, 720), true),
        (wide, (852, 480), true),
        (tall, (720, 1280), true),
        (wide, (720, 1280), false),
        (wide, (640, 480), false),
        ((1280, 720), wide, false),
    ] {
        assert_eq!(
            crate::engine::output_size::shrinks_to(canvas, size),
            fills,
            "{canvas:?} to {size:?}"
        );
    }
}

#[test]
fn picture_shape_rejects_unknown_or_inconsistent_requests() {
    let mut wire = serde_json::to_value(race_start_params()).unwrap();
    wire["picture_shape"] = json!("diagonal");
    assert!(serde_json::from_value::<StartParams>(wire).is_err());
    for (shape, size) in [
        ("match-feed", None),
        ("match-feed", Some("129x480")),
        ("match-feed", Some("126x480")),
        ("match-feed", Some("5000x5000")),
        ("match-feed", Some("x1920")),
        ("vertical", Some("1920x1080")),
        ("widescreen", Some("1080x1920")),
        ("widescreen", Some("3840x2160")),
    ] {
        assert!(
            matches!(
                resolve_session_encode(HardwareKind::Generic, &start(shape, size)),
                Err(EngineError::ParamsInvalid(_))
            ),
            "{shape} {size:?}"
        );
    }
    for field in [
        json!({"locked_size":"1280x720"}),
        json!({"picture_shape":"vertical","locked_size":"1080x1920","composition":{"secondary_input_id":"rear","layout":"pip-bottom-right"}}),
    ] {
        let mut wire = serde_json::to_value(race_start_params()).unwrap();
        wire.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        let params = serde_json::from_value(wire).unwrap();
        assert!(matches!(
            resolve_session_encode(HardwareKind::Generic, &params),
            Err(EngineError::ParamsInvalid(_))
        ));
    }
}

#[test]
fn picture_shape_delta_is_never_a_layout_only_write() {
    for mut wire in [
        json!({"picture_shape":"vertical"}),
        json!({"picture_shape":"widescreen","resolution":"1280x720"}),
    ] {
        let delta: ChangeConfigParams = serde_json::from_value(wire.clone()).unwrap();
        assert!(!delta.is_empty());
        assert_eq!(serde_json::to_value(delta).unwrap(), wire);
        wire["composition"] = json!({"secondary_input_id":"rear","layout":"pip-bottom-right"});
        let delta: ChangeConfigParams = serde_json::from_value(wire).unwrap();
        assert!(!delta.is_composition_only());
    }
}

fn live(engine: &Engine) -> Value {
    serde_json::to_value(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode(),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_vertical_start_and_live_apply_report_real_pixels() {
    gst::init().unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    let reply = engine.start(start("vertical", None)).await.unwrap();
    let before = live(&engine);
    let change = engine
        .change_config(serde_json::from_value(json!({"picture_shape":"widescreen"})).unwrap())
        .await;
    let after = live(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(
        serde_json::to_value(reply).unwrap()["locked_size"],
        "1080x1920"
    );
    assert_eq!(before["resolution"], "1080x1920");
    assert_eq!(before["picture_shape"], "vertical");
    assert_eq!(before["tier"], "1080p");
    let change = change.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Applied);
    assert_eq!(
        serde_json::to_value(change).unwrap()["locked_size"],
        "1920x1080"
    );
    assert_eq!(after["resolution"], "1920x1080");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_restored_matches_refit_without_a_new_measurement() {
    gst::init().unwrap();
    for (size, expected) in [
        ("852x480", "1920x1080"),
        ("1366x768", "1920x1080"),
        ("640x480", "1440x1080"),
        ("480x640", "1080x1440"),
    ] {
        let fixture = Fixture::new();
        let mut engine = fixture.routed_engine(AudioBackend::Alsa);
        fixture.set_transport(&mut engine, Arc::new(StubTransport));
        engine.start(start("match-feed", Some(size))).await.unwrap();
        let before = live(&engine);
        let change = engine
            .change_config(serde_json::from_value(json!({"resolution":"1920x1080"})).unwrap())
            .await
            .unwrap();
        let after = live(&engine);
        engine.stop(None).await.unwrap();
        assert_eq!(before["resolution"], size);
        assert_eq!(change.phase, ConfigChangePhase::Applied);
        assert_eq!(after["resolution"], expected);
    }
}

#[tokio::test]
async fn picture_shape_unavailable_refuses_before_teardown() {
    const CHILD: &str = "CERASTREAM_NO_FIT_APPLY";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }
    gst::init().unwrap();
    gst::Element::register(
        None,
        "rgaconvert",
        gst::Rank::NONE,
        crate::engine::picture_shape::rga::Legacy::static_type(),
    )
    .unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    assert!(!engine
        .capabilities_impl()
        .unwrap()
        .features
        .unwrap()
        .iter()
        .any(|token| token == "picture-shape"));
    assert!(!engine
        .capabilities_impl()
        .unwrap()
        .features
        .unwrap()
        .iter()
        .any(|token| token == "source-orientation"));
    let (probe, factory) = lifecycle_probe(Duration::ZERO);
    engine.set_test_session_factory(factory);
    engine.start(race_start_params()).await.unwrap();
    let before = live(&engine);
    let result = engine
        .change_config(serde_json::from_value(json!({"picture_shape":"vertical"})).unwrap())
        .await;
    let after = live(&engine);
    let stopped = probe.stopped.load(Ordering::SeqCst);
    engine.stop(None).await.unwrap();
    assert!(matches!(result, Err(EngineError::ParamsInvalid(_))));
    assert_eq!(stopped, 0);
    assert_eq!(before["resolution"], "640x480");
    assert_eq!(after["resolution"], "640x480");
}

#[test]
fn picture_shape_exact_tolerance_and_minimum_side() {
    use crate::engine::output_size::refit;
    let mut edge = start("match-feed", Some("1592x900"));
    refit(&mut edge, Resolution::P1080).unwrap();
    assert_eq!(edge.locked_size.as_deref(), Some("1910x1080"));
    let mut thin = start("match-feed", Some("1920x128"));
    refit(&mut thin, Resolution::P1080).unwrap();
    assert_eq!(thin.locked_size.as_deref(), Some("1920x128"));
    assert!(matches!(
        refit(&mut thin, Resolution::P720),
        Err(EngineError::ParamsInvalid(_))
    ));
}
