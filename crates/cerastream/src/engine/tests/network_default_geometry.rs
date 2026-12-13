//! A network ingest (RTMP/SRT) takes no resolution override, so a Start that
//! carries no geometry must encode the geometry its platform advertises for that
//! source in `get-capabilities` (what CeraUI shows), not the 640x480 leg-caps
//! fallback. Rock 5B+, 2026-12-12: an RTMP Start with no geometry went out 640x480.

use super::*;

fn start(pipeline: &str, resolution: Option<&str>, framerate: Option<f64>) -> StartParams {
    StartParams {
        pipeline: pipeline.to_string(),
        resolution: resolution.map(str::to_string),
        framerate,
        ..race_start_params()
    }
}

fn program_caps_and_report(
    platform: HardwareKind,
    params: &StartParams,
) -> (String, (String, f64)) {
    let resolved = resolve_session_encode(platform, params).expect("start resolves");
    (
        leg_output_caps(&resolved.overrides, platform),
        resolved_encode_wire(&resolved.overrides),
    )
}

#[test]
fn network_input_without_geometry_encodes_the_advertised_default() {
    for (platform, pipeline, caps, fps) in [
        (
            HardwareKind::Rk3588,
            "rtmp",
            "width=1920,height=1080,framerate=30/1",
            30.0,
        ),
        (
            HardwareKind::Rk3588,
            "srt",
            "width=1920,height=1080,framerate=30/1",
            30.0,
        ),
        (
            HardwareKind::Jetson,
            "rtmp",
            "width=1920,height=1080,framerate=25/1",
            25.0,
        ),
        (
            HardwareKind::Jetson,
            "srt",
            "width=1920,height=1080,framerate=30/1",
            30.0,
        ),
        (
            HardwareKind::N100,
            "rtmp",
            "width=1920,height=1080,framerate=30/1",
            30.0,
        ),
    ] {
        let (out_caps, reported) = program_caps_and_report(platform, &start(pipeline, None, None));
        assert!(
            out_caps.ends_with(caps),
            "{platform:?} {pipeline} encodes {out_caps}"
        );
        assert_eq!(
            reported,
            ("1920x1080".to_string(), fps),
            "{platform:?} {pipeline} reports what it encodes"
        );
    }
}

#[test]
fn explicit_geometry_wins_over_the_network_default() {
    for (resolution, framerate, expected) in [
        (Some("1280x720"), Some(60.0), ("1280x720", 60.0)),
        (Some("1280x720"), None, ("1280x720", 30.0)),
        (None, Some(25.0), ("1920x1080", 25.0)),
    ] {
        let (_, reported) =
            program_caps_and_report(HardwareKind::Rk3588, &start("rtmp", resolution, framerate));
        assert_eq!(
            reported,
            (expected.0.to_string(), expected.1),
            "request {resolution:?} @ {framerate:?}"
        );
    }
}

#[test]
fn capture_sources_and_unoffered_network_sources_keep_the_fallback() {
    for (platform, pipeline) in [
        (HardwareKind::Rk3588, "hdmi"),
        (HardwareKind::Rk3588, "usb_mjpeg"),
        (HardwareKind::Rk3588, "libuvch264"),
        (HardwareKind::Rk3588, "test"),
        (HardwareKind::Generic, "rtmp"),
        (HardwareKind::N100, "srt"),
    ] {
        let (out_caps, reported) = program_caps_and_report(platform, &start(pipeline, None, None));
        assert!(
            out_caps.ends_with("width=640,height=480,framerate=30/1"),
            "{platform:?} {pipeline} encodes {out_caps}"
        );
        assert_eq!(
            reported,
            ("640x480".to_string(), 30.0),
            "{platform:?} {pipeline}"
        );
    }
}

/// The idle preview follows the CONFIGURED geometry, so a network default must not
/// be recorded or a camera previewed afterwards would inherit it. A forced
/// passthrough is refused right after the record, before any GStreamer work.
#[test]
fn network_default_is_not_recorded_as_the_configured_preview_geometry() {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let mut params = start("rtmp", None, Some(60.0));
    params.video_passthrough = Some(VideoPassthrough::Force);
    let Err(refusal) = engine.build_session(&params) else {
        panic!("a network ingest is never passthrough-eligible");
    };
    assert!(
        matches!(&refusal, EngineError::ParamsInvalid(message) if message.contains("video_passthrough=force is not eligible")),
        "{refusal:?}"
    );
    assert_eq!(
        engine.preview_leg.capture_geometry().current(),
        Overrides {
            framerate: Some(Framerate::F60),
            ..Overrides::default()
        }
    );
}
