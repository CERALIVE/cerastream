use std::process::Command;

use cerastream_core::config::{Config, PreviewEncodeMode};
use cerastream_core::graph::{render_launch_string, ElementSpec, GraphSpec};
use cerastream_core::preview::{PreviewActivation, PreviewEvent, PreviewSourceFailure};
use cerastream_hal::HardwareKind;

use super::super::session::resolve_session_encode_with_audio_backend;
use super::*;

fn test_tail(platform: HardwareKind, codec: &str) -> GraphSpec {
    let params = serde_json::from_value(serde_json::json!({
        "pipeline": "test",
        "codec": codec,
        "srt": { "host": "127.0.0.1", "port": 9000, "latency_ms": 200 },
        "bitrate": { "min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive" }
    }))
    .expect("Test Pattern start params");
    let resolved =
        resolve_session_encode_with_audio_backend(platform, &params, AudioBackend::Alsa, None)
            .expect("resolve Test Pattern encode");
    build_encode_tail_spec(&resolved.base, resolved.video).expect("assemble program tail")
}

fn engine_with_publisher(platform: HardwareKind, requested: PreviewEncodeMode) -> Engine {
    gst::init().expect("GStreamer init");
    let mut config = Config::default();
    config.preview.preview_encode = requested;
    let engine = Engine::new(config, platform);
    engine.set_preview_publisher(tokio::sync::broadcast::channel(8).0);
    engine
}

fn factory<'a>(tail: &'a GraphSpec, name: &str) -> Option<&'a str> {
    tail.elements
        .iter()
        .find(|element| element.name.as_deref() == Some(name))
        .map(|element| element.factory.as_str())
}

fn hardware_preview_available(engine: &Engine) -> bool {
    engine.preview_encode_resolution().is_hardware()
        && gst::ElementFactory::find("rgaconvert").is_some()
}

#[test]
fn rk3588_live_software_preview_does_not_block_the_program() {
    const CHILD: &str = "CERASTREAM_TEST_RK3588_LIVE_SOFTWARE_PREVIEW";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "engine::build::live_preview_tail_tests::rk3588_live_software_preview_does_not_block_the_program",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("CERASTREAM_ALLOW_SOFTWARE_PIXEL")
            .output()
            .expect("capture engine warning");
        let stderr = String::from_utf8(output.stderr).expect("engine stderr is UTF-8");
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with("rk3588-live-preview "))
                .count(),
            1,
            "{stderr}"
        );
        assert!(stderr.contains("requested=software"), "{stderr}");
        assert!(
            stderr.contains("reason=software-path-not-permitted"),
            "{stderr}"
        );
        return;
    }

    let platform = HardwareKind::Rk3588;
    let mut tail = test_tail(platform, "h265");
    let engine = engine_with_publisher(platform, PreviewEncodeMode::Software);
    let mut events = engine
        .preview_publisher
        .get()
        .expect("publisher")
        .subscribe();
    engine
        .preview_leg
        .enter_session()
        .expect("release idle preview");
    let (publisher, resolution) = engine
        .prepare_preview_tail(&mut tail, (640, 360))
        .expect("a legacy Software preview preference must not veto the RK3588 program");

    assert!(!tail.elements.iter().any(|e| e.factory == "videoscale"));
    let encoder = tail
        .role_index(cerastream_core::graph::Role::Encoder)
        .expect("program encoder");
    assert_eq!(tail.elements[encoder].factory, "mpph265enc");
    assert_eq!(
        engine.cfg.lock().preview.preview_encode,
        PreviewEncodeMode::Software
    );
    let hardware = hardware_preview_available(&engine_with_publisher(
        platform,
        PreviewEncodeMode::Hardware,
    ));
    if hardware {
        assert!(publisher.is_some());
        assert_eq!(factory(&tail, "preview_scale"), Some("rgaconvert"));
        assert_eq!(
            resolution
                .realized()
                .expect("hardware preview")
                .realized_element,
            "mpph264enc"
        );
    } else {
        assert!(publisher.is_none());
        assert!(resolution.realized().is_none());
        assert!(matches!(
            events.try_recv(),
            Ok(PreviewEvent::SourceFailed(
                PreviewSourceFailure::PipelineFailed
            ))
        ));
        let control = engine.preview_leg_control();
        assert_eq!(
            control.session_failure(),
            Some(PreviewSourceFailure::PipelineFailed)
        );
        assert_eq!(
            control.activate(None),
            PreviewActivation::Failed(PreviewSourceFailure::PipelineFailed)
        );
        engine.preview_leg.leave_session();
        assert_eq!(control.session_failure(), None);
        assert_eq!(
            control.activate(None),
            PreviewActivation::Failed(PreviewSourceFailure::NoSourceApplied)
        );
        assert_eq!(
            render_launch_string(&tail),
            render_launch_string(&test_tail(platform, "h265"))
        );
    }
}

#[test]
fn rk3588_live_preview_does_not_bypass_the_program_guard() {
    let platform = HardwareKind::Rk3588;
    let mut tail = test_tail(platform, "h265");
    let scale = tail.push(ElementSpec::new("videoscale"));
    let next = tail.links[0].to;
    tail.links[0].to = scale;
    tail.link(scale, next);
    let engine = engine_with_publisher(platform, PreviewEncodeMode::Software);

    assert!(matches!(
        engine.prepare_preview_tail(&mut tail, (640,360)),
        Err(EngineError::ParamsInvalid(message))
            if message == "software-pixel-path-rejected: RK3588 graph contains factory 'videoscale'"
    ));
}

#[test]
fn generic_live_preview_keeps_the_software_branch() {
    let platform = HardwareKind::Generic;
    for requested in [PreviewEncodeMode::Software, PreviewEncodeMode::Hardware] {
        let mut tail = test_tail(platform, "h264");
        let engine = engine_with_publisher(platform, requested);
        let (publisher, resolution) = engine
            .prepare_preview_tail(&mut tail, (640, 360))
            .expect("assemble");
        assert!(publisher.is_some());
        assert_eq!(factory(&tail, "preview_scale"), Some("videoscale"));
        let actual = resolution.realized().expect("software preview");
        assert_eq!(actual.realized_element, "x264enc");
        assert_eq!(actual.fallback_reason, None);
    }
}

#[test]
fn rk3588_live_hardware_preview_attaches_only_after_preflight() {
    let platform = HardwareKind::Rk3588;
    let mut tail = test_tail(platform, "h265");
    let engine = engine_with_publisher(platform, PreviewEncodeMode::Hardware);
    let hardware = hardware_preview_available(&engine);

    let (publisher, resolution) = engine
        .prepare_preview_tail(&mut tail, (640, 360))
        .expect("unavailable hardware preview must not veto the RK3588 program");

    if hardware {
        assert!(publisher.is_some());
        assert_eq!(factory(&tail, "preview_scale"), Some("rgaconvert"));
        let actual = resolution.realized().expect("hardware preview");
        assert_eq!(actual.realized_element, "mpph264enc");
        assert_eq!(actual.fallback_reason, None);
    } else {
        assert!(publisher.is_none());
        assert!(resolution.realized().is_none());
        assert_eq!(
            render_launch_string(&tail),
            render_launch_string(&test_tail(platform, "h265"))
        );
    }
}

#[test]
fn rk3588_late_encoder_property_refusal_leaves_program_without_preview() {
    let platform = HardwareKind::Rk3588;
    let engine = engine_with_publisher(platform, PreviewEncodeMode::Hardware);
    gst::ElementFactory::make("x264enc")
        .build()
        .expect("the fixture factory must construct");
    let mut refused = super::super::preview_encode::preview_capability(platform).unwrap();
    refused.element = "x264enc";
    refused.static_properties = &[("no-such-preview-property", "1")];
    *engine.preview_capability_override.lock() = Some(refused);
    let mut observer = engine.preview_publisher.get().unwrap().subscribe();
    let mut tail = test_tail(platform, "h265");
    let unspliced = render_launch_string(&tail);
    let (publisher, resolution) = engine.prepare_preview_tail(&mut tail, (640, 360)).unwrap();

    assert_eq!(
        resolution.encode,
        Err(PreviewEncodeFallback::PropertyFailure {
            property: "no-such-preview-property".into(),
        })
    );
    assert!(publisher.is_none());
    assert!(resolution.realized().is_none());
    assert_eq!(render_launch_string(&tail), unspliced);
    assert!(matches!(
        observer.try_recv(),
        Ok(PreviewEvent::SourceFailed(
            PreviewSourceFailure::PipelineFailed
        ))
    ));
}

/// A hardware preview encoder that constructs and then refuses a declared
/// property leaves the preview out and says so; software never stands in.
#[test]
fn a_refused_hardware_preview_encoder_is_never_replaced_by_software() {
    let platform = HardwareKind::Generic;
    let mut tail = test_tail(platform, "h264");
    let engine = engine_with_publisher(platform, PreviewEncodeMode::Hardware);
    // `x264enc` constructs on this host and refuses RK3588's declared `rc-mode`.
    *engine.preview_capability_override.lock() = Some(cerastream_hal::PreviewEncoderSpec {
        element: "x264enc",
        ..crate::engine::preview_encode::preview_capability(HardwareKind::Rk3588)
            .expect("RK3588 preview descriptor")
    });
    let mut events = engine
        .preview_publisher
        .get()
        .expect("publisher")
        .subscribe();
    engine
        .preview_leg
        .enter_session()
        .expect("release idle preview");

    let (publisher, resolution) = engine
        .prepare_preview_tail(&mut tail, (640, 360))
        .expect("a refused preview encoder must not veto the program");

    assert!(publisher.is_none());
    assert!(resolution.realized().is_none());
    assert_eq!(
        render_launch_string(&tail),
        render_launch_string(&test_tail(platform, "h264"))
    );
    assert!(matches!(
        events.try_recv(),
        Ok(PreviewEvent::SourceFailed(
            PreviewSourceFailure::PipelineFailed
        ))
    ));
    assert_eq!(
        engine.preview_leg_control().session_failure(),
        Some(PreviewSourceFailure::PipelineFailed)
    );
}
