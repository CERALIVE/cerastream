use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::graph::{Framerate, Overrides, Resolution, VideoCodec};
use cerastream_core::sources::{
    CapsEntry, DeviceRegistry, DiscoveredDevice, InputKind, NullSink, SourceSpec,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::messages::StartParams;

use super::capture::source_mode::{SourceMode, SourceModeClass};
use super::capture::{CaptureIntent, CaptureLegBuild};
use super::held_devices::leg_input_kind;
use super::{Engine, Session};

fn camera(id: &str, media: &str, resolution: Resolution, rate: &str) -> DiscoveredDevice {
    let (width, height) = resolution.dims();
    DiscoveredDevice::video(id, id).with_caps_entries(vec![CapsEntry::new(media)
        .dims(width, height)
        .framerate(rate)])
}

fn registry(devices: Vec<DiscoveredDevice>) -> DeviceRegistry {
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for device in devices {
        registry.observe_added(device, now);
    }
    registry.flush(now);
    registry
}

fn request(selected: &str) -> StartParams {
    let mut request: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline": "auto",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive"},
        "video_passthrough": "off", "audio": {"mode": "none"}
    }))
    .expect("valid session request");
    request.input_id = Some(selected.to_string());
    request.resolution = Some("3840x2160".to_string());
    request.framerate = Some(59.94);
    request
}

fn fake_engine(devices: Vec<DiscoveredDevice>, unavailable: Option<&'static str>) -> Engine {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
        if unavailable == Some(id) {
            Ok(None)
        } else {
            super::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
                .map(Some)
        }
    }));
    *engine.device_registry.lock().expect("registry") = registry(devices);
    engine
}

fn leg_build<'a>(selected: &'a str, overrides: &'a Overrides) -> CaptureLegBuild<'a> {
    CaptureLegBuild {
        out_caps: "video/x-raw,format=I420,width=3840,height=2160,framerate=60000/1001",
        intent: CaptureIntent::Auto,
        selected: Some(selected),
        overrides,
        platform: HardwareKind::Generic,
        video: VideoCodec::X264,
        input_mode: None,
    }
}

fn session_mode() -> Overrides {
    Overrides {
        resolution: Some(Resolution::P2160),
        framerate: Some(Framerate::F5994),
        ..Overrides::default()
    }
}

#[test]
fn an_unconfigured_backup_keeps_its_unconstrained_source() {
    let backup = camera("backup", "image/jpeg", Resolution::P2160, "30/1");
    let overrides = Overrides::default();
    let build = leg_build("chosen", &overrides);
    let (resolved, mode) = build.per_device(&backup);
    assert_eq!(resolved, overrides);
    assert_eq!(mode, None);
}

fn built_session(engine: &Engine, selected: &str) -> Session {
    engine
        .build_session(&request(selected))
        .expect("fake capture session")
}

#[test]
fn a_backup_that_cannot_reach_the_session_rate_opens_at_its_best_rate() {
    let selected = camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001");
    let backup = camera("backup", "image/jpeg", Resolution::P2160, "30/1");
    let engine = fake_engine(vec![selected, backup.clone()], None);
    let overrides = session_mode();
    let (resolved, _) = leg_build("chosen", &overrides).per_device(&backup);

    let kind = leg_input_kind(
        &CaptureLegBuild {
            overrides: &resolved,
            ..leg_build("chosen", &overrides)
        },
        &backup,
    )
    .expect("backup kind");
    assert!(matches!(
        kind,
        InputKind::Mjpeg {
            framerate: Some(Framerate::F30),
            ..
        }
    ));
    let source = SourceSpec::build(kind);
    assert!(source
        .elements
        .iter()
        .flat_map(|element| &element.props)
        .any(|(_, value)| value.contains("framerate=30/1")));
    let session = built_session(&engine, "chosen");
    assert_eq!(
        session
            .legs
            .iter()
            .find(|leg| leg.id == "backup")
            .unwrap()
            .source_mode
            .unwrap()
            .framerate,
        Framerate::F30
    );
}

#[test]
fn a_backup_smaller_than_the_session_opens_at_its_largest_mode() {
    let selected = camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001");
    let backup = camera("backup", "image/jpeg", Resolution::P1080, "30/1");
    let engine = fake_engine(vec![selected, backup.clone()], None);
    let overrides = session_mode();
    let (resolved, _) = leg_build("chosen", &overrides).per_device(&backup);
    let kind = leg_input_kind(
        &CaptureLegBuild {
            overrides: &resolved,
            ..leg_build("chosen", &overrides)
        },
        &backup,
    )
    .expect("backup kind");
    assert!(matches!(
        kind,
        InputKind::Mjpeg {
            resolution: Some(Resolution::P1080),
            ..
        }
    ));
    assert_eq!(
        built_session(&engine, "chosen")
            .legs
            .iter()
            .find(|leg| leg.id == "backup")
            .unwrap()
            .source_mode
            .unwrap()
            .resolution,
        Resolution::P1080
    );
}

#[test]
fn the_selected_leg_keeps_the_exact_session_mode() {
    let selected = camera("chosen", "image/jpeg", Resolution::P1080, "30/1");
    let overrides = session_mode();
    let build = leg_build("chosen", &overrides);
    let (resolved, _) = build.per_device(&selected);
    let expected = leg_input_kind(&build, &selected).expect("original selected kind");
    let actual = leg_input_kind(
        &CaptureLegBuild {
            overrides: &resolved,
            ..build
        },
        &selected,
    )
    .expect("selected kind");
    assert_eq!(resolved, overrides);
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        InputKind::Mjpeg {
            device: Some("chosen".to_string()),
            resolution: Some(Resolution::P2160),
            framerate: Some(Framerate::F5994)
        }
    );
}

#[test]
fn failover_prefers_a_native_backup_over_a_retimed_one() {
    let devices = vec![
        camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
        camera("retimed", "image/jpeg", Resolution::P2160, "30/1"),
        camera("native", "image/jpeg", Resolution::P2160, "60000/1001"),
    ];
    let engine = fake_engine(devices, Some("chosen"));
    let session = built_session(&engine, "chosen");
    assert_eq!(session.select_failover_leg().as_deref(), Some("native"));
}

#[test]
fn failover_prefers_the_higher_rate_retimed_backup() {
    let devices = vec![
        camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
        camera("slow", "image/jpeg", Resolution::P2160, "25/1"),
        camera("fast", "image/jpeg", Resolution::P2160, "30/1"),
    ];
    let engine = fake_engine(devices, Some("chosen"));
    assert_eq!(
        built_session(&engine, "chosen")
            .select_failover_leg()
            .as_deref(),
        Some("fast")
    );
}

#[test]
fn synthetic_patterns_are_never_an_automatic_failover_target() {
    let engine = fake_engine(
        vec![
            camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
            camera("backup", "image/jpeg", Resolution::P1080, "30/1"),
        ],
        None,
    );
    let mut session = built_session(&engine, "chosen");
    session.degrade_capture_leg("chosen");
    assert_eq!(session.select_failover_leg().as_deref(), Some("backup"));
    session.repoint_active_to_first_leg();
    assert_eq!(session.active, "backup");
}

#[test]
fn no_capture_candidate_keeps_the_existing_last_resort() {
    let engine = fake_engine(
        vec![camera(
            "chosen",
            "image/jpeg",
            Resolution::P2160,
            "60000/1001",
        )],
        None,
    );
    let mut session = built_session(&engine, "chosen");
    session.degrade_capture_leg("chosen");
    assert_eq!(session.select_failover_leg(), None);
    session.repoint_active_to_first_leg();
    assert_eq!(session.active, "a");
}

#[test]
fn the_switch_roster_reports_each_capture_target_source_mode() {
    let engine = fake_engine(
        vec![
            camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
            camera("backup", "image/jpeg", Resolution::P1080, "30/1"),
        ],
        None,
    );
    let session = built_session(&engine, "chosen");
    let targets = session.switch_targets();
    let chosen = targets
        .iter()
        .find(|target| target.input_id == "chosen")
        .unwrap();
    let backup = targets
        .iter()
        .find(|target| target.input_id == "backup")
        .unwrap();
    assert_eq!(
        (
            chosen.source_width,
            chosen.source_height,
            chosen.source_framerate
        ),
        (Some(3840), Some(2160), Some(59.94))
    );
    assert_eq!(
        (
            backup.source_width,
            backup.source_height,
            backup.source_framerate
        ),
        (Some(1920), Some(1080), Some(30.0))
    );
    assert!(targets
        .iter()
        .filter(|target| target.input_id == "a" || target.input_id == "b")
        .all(|target| target.source_width.is_none()));
}

#[test]
fn a_rejoined_backup_recomputes_its_mode() {
    let available = Arc::new(AtomicBool::new(false));
    let engine = fake_engine(
        vec![
            camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
            camera("backup", "image/jpeg", Resolution::P1080, "30/1"),
        ],
        None,
    );
    let flag = Arc::clone(&available);
    engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
        if id == "backup" && !flag.load(Ordering::Relaxed) {
            return Ok(None);
        }
        super::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    let session = built_session(&engine, "chosen");
    assert!(session.degraded_inputs.iter().any(|id| id == "backup"));
    engine.inner.lock().session = Some(session);
    *engine.device_registry.lock().expect("registry") = registry(vec![
        camera("chosen", "image/jpeg", Resolution::P2160, "60000/1001"),
        camera("backup", "image/jpeg", Resolution::P1080, "25/1"),
    ]);
    available.store(true, Ordering::Relaxed);
    engine.capture_rebind_tick();
    let inner = engine.inner.lock();
    let rejoined = inner
        .session
        .as_ref()
        .unwrap()
        .legs
        .iter()
        .find(|leg| leg.id == "backup")
        .expect("rejoined backup");
    assert_eq!(
        rejoined.source_mode,
        Some(SourceMode {
            resolution: Resolution::P1080,
            framerate: Framerate::F25,
            class: SourceModeClass::RetimedRescaled
        })
    );
}
