use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::messages::StartParams;
use serde_json::json;

use super::capture_resilience::StartOrigin;
use super::session::resolve_session_encode;
use super::Engine;
use super::{decide_passthrough, GopProbe, PassthroughDecision, PassthroughIneligible};
use cerastream_core::sources::InputKind;
use cerastream_ipc::constants::ROUTE_REASONS;
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::VideoPassthrough;
use cerastream_ipc::EventBus;
use gstreamer::prelude::*;

fn reported_reason(session: &super::Session) -> String {
    let wire = serde_json::to_value(session.active_encode()).unwrap();
    let reason = wire["route_reason"].as_str().expect("route reason");
    assert!(ROUTE_REASONS.contains(&reason), "unlisted reason {reason}");
    reason.to_owned()
}

#[test]
fn route_reason_composition_mode_is_reported_on_the_wire() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut session = super::Session::fake(engine.make_transport_unconnected().unwrap());
    session.mode = super::SessionMode::Composition;
    assert_eq!(reported_reason(&session), "composition");
}

#[test]
fn route_reason_passthrough_mode_is_reported_on_the_wire() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut session = super::Session::fake(engine.make_transport_unconnected().unwrap());
    session.mode = super::SessionMode::Passthrough;
    assert_eq!(reported_reason(&session), "passthrough");
}

#[test]
fn route_reason_survives_the_real_network_codec_announcement() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    let params: StartParams = serde_json::from_value(json!({
        "pipeline": "srt",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000},
        "audio": {"mode": "none"}
    }))
    .unwrap();
    let session = engine.build_session(&params).expect("network session");
    let demux = session
        .pipeline
        .children()
        .into_iter()
        .find(|element| {
            element
                .factory()
                .is_some_and(|factory| factory.name() == "decodebin")
        })
        .expect("production network decodebin");
    let source = gstreamer::ElementFactory::make("identity").build().unwrap();
    let pad = source.static_pad("src").unwrap();
    let caps = gstreamer::Caps::builder("video/x-h264").build();
    assert!(demux.emit_by_name::<bool>("autoplug-continue", &[&pad, &caps]));
    let event = events
        .try_recv()
        .expect("codec announcement")
        .params
        .clone();
    assert!(matches!(event, Event::Status { .. }));
    let wire = serde_json::to_value(EventEnvelope::new(event)).unwrap();
    assert_eq!(
        wire["params"]["active_encode"]["route_reason"],
        "not-compressed"
    );
    assert_eq!(wire["params"]["active_encode"]["input_codec"], "h264");
    assert_eq!(reported_reason(&session), "not-compressed");
}

#[test]
fn default_codec_reports_the_engine_default_per_platform() {
    for (kind, expected) in [
        (HardwareKind::Generic, "h264"),
        (HardwareKind::Jetson, "h265"),
        (HardwareKind::N100, "h265"),
        (HardwareKind::Rk3588, "h265"),
    ] {
        let caps = Engine::new(Config::default(), kind)
            .capabilities_impl()
            .expect("capabilities");
        assert_eq!(
            serde_json::to_value(caps).unwrap()["encoder"]["default_codec"],
            expected,
            "{kind:?}"
        );
    }
}

#[test]
fn route_reason_on_a_built_fixed_test_pattern_session() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    for (mode, expected) in [("auto", "not-compressed"), ("off", "passthrough-off")] {
        let params: StartParams = serde_json::from_value(json!({
            "pipeline": "test", "video_passthrough": mode,
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "fixed"},
            "audio": {"mode": "none"}
        }))
        .unwrap();
        let session = engine.build_session(&params).expect("test-pattern session");
        assert_eq!(
            serde_json::to_value(session.active_encode()).unwrap()["route_reason"],
            expected
        );
    }
}

#[test]
fn route_reason_matrix_reaches_active_encode_without_changing_probe_telemetry() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let params: StartParams = serde_json::from_value(json!({
        "pipeline": "test",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000},
        "audio": {"mode": "none"}
    }))
    .unwrap();
    let compressed = InputKind::UvcH264 {
        index: None,
        resolution: None,
        framerate: None,
        profile_high: false,
    };
    let eligible = GopProbe::Eligible {
        duration_ms: 1200,
        mode: None,
    };
    let mut cases = vec![
        (
            VideoPassthrough::Off,
            false,
            Ok(compressed.clone()),
            eligible,
            "passthrough-off",
        ),
        (
            VideoPassthrough::On,
            true,
            Ok(compressed.clone()),
            eligible,
            "adaptive-active",
        ),
        (
            VideoPassthrough::On,
            false,
            Ok(compressed.clone()),
            GopProbe::Ineligible { duration_ms: 900 },
            "gop-too-long",
        ),
        (
            VideoPassthrough::On,
            false,
            Ok(compressed.clone()),
            GopProbe::Unknown { duration_ms: 50 },
            "gop-unknown",
        ),
        (
            VideoPassthrough::On,
            false,
            Ok(compressed),
            GopProbe::ReleaseLate { duration_ms: 1300 },
            "camera-close-slow",
        ),
    ];
    for (gate, expected) in [
        (PassthroughIneligible::NotCompressed, "not-compressed"),
        (PassthroughIneligible::CrossCodec, "cross-codec"),
        (PassthroughIneligible::OverlayEnabled, "overlay-enabled"),
        (PassthroughIneligible::CapsChange, "caps-change"),
    ] {
        cases.push((VideoPassthrough::On, false, Err(gate), eligible, expected));
    }
    for (mode, adaptive, static_result, probe, expected) in cases {
        let decision = decide_passthrough(mode, adaptive, static_result, || probe);
        let PassthroughDecision::Transcode {
            gop_probe_outcome,
            gop_probe_ms,
            log_reason,
        } = decision
        else {
            panic!("expected a transcode decision for {expected}")
        };
        let session = engine
            .build_transcode_session(
                &params,
                resolve_session_encode(HardwareKind::Generic, &params).unwrap(),
                (gop_probe_outcome, gop_probe_ms),
                Some(log_reason),
                None,
                StartOrigin::Operator,
            )
            .expect("real transcode session with a synthetic source");
        let report = session.active_encode();
        assert_eq!(report.route_reason.as_deref(), Some(expected));
        assert_eq!(reported_reason(&session), expected);
        assert_eq!(report.gop_probe_outcome.as_deref(), Some(gop_probe_outcome));
        assert_eq!(report.gop_probe_ms, gop_probe_ms);
        eprintln!("route_reason={expected}, probe={gop_probe_outcome}, ms={gop_probe_ms:?}");
    }
}

#[test]
fn route_reason_for_a_passthrough_suspend_projection_is_distinct_from_operator_off() {
    gstreamer::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let intended: StartParams = serde_json::from_value(json!({
        "pipeline": "test", "video_passthrough": "force", "input_id": "a",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000},
        "audio": {"mode": "none"}
    }))
    .unwrap();
    let projection = {
        let mut inner = engine.inner.lock();
        inner.intent.on_operator_start(intended);
        assert!(super::passthrough_suspend::request_passthrough_suspend(
            &mut inner, "a"
        ));
        inner
            .intent
            .take_pending()
            .expect("suspend projection")
            .projection
    };
    for (origin, expected) in [
        (StartOrigin::Internal, "passthrough-suspended"),
        (StartOrigin::Operator, "passthrough-off"),
    ] {
        let session = engine
            .build_session_with_origin(
                &projection,
                cerastream_core::config::AudioBackend::Alsa,
                origin,
            )
            .expect("suspended synthetic session");
        assert_eq!(
            session.active_encode().route_reason.as_deref(),
            Some(expected)
        );
        assert_eq!(reported_reason(&session), expected);
    }
}
