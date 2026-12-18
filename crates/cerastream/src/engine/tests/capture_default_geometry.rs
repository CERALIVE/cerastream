//! A capture Start that carries no resolution encodes what CeraUI's encoder
//! dialog shows for the source (`seededAxisSelection`): 1080p, stepped onto the
//! sizes the camera offers. Rock 5B+, 2026-12-13: HDMI with nothing saved went
//! out at 640x480 while the dialog showed 1080p. The default is an encode size
//! only: the capture side keeps the request, so a camera negotiates as before.

use super::*;
use crate::engine::capture_resilience::StartOrigin;
use crate::engine::session::resolve_session_encode_with_audio_backend;
use cerastream_core::sources::DvMode;

fn start(pipeline: &str) -> StartParams {
    StartParams {
        pipeline: pipeline.to_string(),
        ..race_start_params()
    }
}

fn camera(path: &str, modes: &[(&str, u32, u32)]) -> DiscoveredDevice {
    DiscoveredDevice::video("Camera", path).with_caps_entries(
        modes
            .iter()
            .map(|(media, width, height)| {
                CapsEntry::new(media)
                    .dims(*width, *height)
                    .framerate("30/1")
            })
            .collect(),
    )
}

fn discover(engine: &Engine, devices: &[&DiscoveredDevice]) {
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for device in devices {
        registry.observe_added((*device).clone(), now);
    }
    registry.flush(now);
    *engine.device_registry_guard() = registry;
}

/// The HDMI receiver as `rk_hdmirx` enumerates it (its driver's range bounds,
/// never a mode), with the signal discovery last sampled, if any.
fn hdmi(signal: Option<(u32, u32, &str)>) -> DiscoveredDevice {
    let mut port =
        DiscoveredDevice::video("HDMI", "/dev/video0").with_caps_entries(vec![CapsEntry::new(
            "video/x-raw",
        )
        .dims(32768, 32768)
        .framerate("2147483647/1")]);
    port.dv_timings = signal.map(|(width, height, framerate)| {
        DvProbe::Locked(DvMode {
            width,
            height,
            framerate: framerate.to_string(),
        })
    });
    port
}

#[test]
fn capture_start_without_a_resolution_encodes_what_the_dialog_shows() {
    let mjpeg = |sizes: &[(u32, u32)]| {
        let modes: Vec<_> = sizes.iter().map(|&(w, h)| ("image/jpeg", w, h)).collect();
        camera("/dev/video7", &modes)
    };
    let dual = camera(
        "/dev/video7",
        &[
            ("video/x-h264", 3840, 2160),
            ("video/x-h264", 1920, 1080),
            ("image/jpeg", 1280, 720),
            ("image/jpeg", 640, 480),
        ],
    );
    let rk = HardwareKind::Rk3588;
    for (case, platform, pipeline, input_mode, device, expected) in [
        (
            "4K60 HDMI signal",
            rk,
            "hdmi",
            None,
            Some(hdmi(Some((3840, 2160, "60/1")))),
            "1920x1080",
        ),
        (
            "720p50 HDMI signal",
            rk,
            "hdmi",
            None,
            Some(hdmi(Some((1280, 720, "50/1")))),
            "1280x720",
        ),
        (
            "HDMI signal never sampled",
            rk,
            "hdmi",
            None,
            Some(hdmi(None)),
            "1920x1080",
        ),
        (
            "camera with 1080p",
            rk,
            "usb_mjpeg",
            None,
            Some(mjpeg(&[(1920, 1080), (1280, 720)])),
            "1920x1080",
        ),
        (
            "camera topping out at 720p",
            rk,
            "usb_mjpeg",
            None,
            Some(mjpeg(&[(1280, 720), (640, 480)])),
            "1280x720",
        ),
        (
            "4K camera without 1080p steps down",
            rk,
            "usb_mjpeg",
            None,
            Some(mjpeg(&[(3840, 2160), (1280, 720)])),
            "1280x720",
        ),
        (
            "camera above 1080p only steps up",
            rk,
            "usb_mjpeg",
            None,
            Some(mjpeg(&[(3840, 2160), (2560, 1440)])),
            "2560x1440",
        ),
        (
            "same camera on a 1080p platform",
            HardwareKind::Generic,
            "v4l_mjpeg",
            None,
            Some(mjpeg(&[(3840, 2160), (2560, 1440)])),
            "1920x1080",
        ),
        (
            "dual-format camera, H.264 by precedence",
            rk,
            "libuvch264",
            None,
            Some(dual.clone()),
            "1920x1080",
        ),
        (
            "dual-format camera, MJPEG mode",
            rk,
            "libuvch264",
            Some(CaptureDeviceKind::Mjpeg),
            Some(dual),
            "1280x720",
        ),
        (
            "camera with unprobed modes",
            rk,
            "usb_mjpeg",
            None,
            Some(camera("/dev/video7", &[])),
            "1920x1080",
        ),
        (
            "Cam Link fixed at its advertised default",
            HardwareKind::Generic,
            "camlink",
            None,
            Some(camera("/dev/video7", &[("video/x-raw", 1280, 720)])),
            "1920x1080",
        ),
        ("no camera known", rk, "hdmi", None, None, "1920x1080"),
        ("no camera known", rk, "usb_mjpeg", None, None, "1920x1080"),
        ("no camera known", rk, "libuvch264", None, None, "1920x1080"),
    ] {
        let mut params = start(pipeline);
        params.input_mode = input_mode;
        let resolved = resolve_session_encode_with_audio_backend(
            platform,
            &params,
            AudioBackend::Alsa,
            device.as_ref(),
        )
        .expect(case);
        let (width, height) = expected.split_once('x').expect("WxH");
        let leg_caps = leg_output_caps(&resolved.overrides, platform);
        assert!(
            leg_caps.ends_with(&format!("width={width},height={height},framerate=30/1")),
            "{case} ({pipeline}) encodes {leg_caps}"
        );
        assert_eq!(
            resolved_encode_wire(&resolved.overrides),
            (expected.to_string(), 30.0),
            "{case} ({pipeline}) reports what it encodes"
        );
        assert_eq!(
            resolved.requested.resolution, None,
            "{case}: the capture side keeps the request"
        );
    }
}

/// The caps of the program's own legs (both test patterns and black standby):
/// every leg is normalized to the size the encoder is configured for.
fn program_leg_caps(session: &Session) -> Vec<String> {
    session
        .pipeline
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|element| element.factory().is_some_and(|f| f.name() == "capsfilter"))
        .map(|element| element.property::<gst::Caps>("caps").to_string())
        .filter(|caps| caps.contains("colorimetry"))
        .collect()
}

/// The real session build on a software-encode board, capture legs stubbed: the
/// size it reports is the size its legs are normalized to, it is the SELECTED
/// camera's default, and an explicit value wins field by field.
#[test]
fn a_capture_build_encodes_and_reports_the_selected_cameras_default() {
    gst::init().expect("GStreamer");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        crate::engine::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    let wide = camera(
        "/dev/video8",
        &[("image/jpeg", 1920, 1080), ("image/jpeg", 1280, 720)],
    );
    let small = camera(
        "/dev/video9",
        &[("image/jpeg", 1280, 720), ("image/jpeg", 640, 480)],
    );
    discover(&engine, &[&wide, &small]);
    for (resolution, framerate, expected) in [
        (
            None,
            None,
            ("1280x720", 30.0, "width=(int)1280, height=(int)720"),
        ),
        (
            None,
            Some(25.0),
            ("1280x720", 25.0, "width=(int)1280, height=(int)720"),
        ),
        (
            Some("1920x1080"),
            None,
            ("1920x1080", 30.0, "width=(int)1920, height=(int)1080"),
        ),
    ] {
        let mut params = start("v4l_mjpeg");
        params.input_id = Some(small.id.clone());
        params.resolution = resolution.map(str::to_string);
        params.framerate = framerate;
        let mut session = engine
            .build_session(&params)
            .expect("the capture session builds");
        let reported = (session.encode_resolution.clone(), session.encode_framerate);
        let legs = program_leg_caps(&session);
        let _ = session.pipeline.set_state(gst::State::Null);
        session.teardown();
        assert_eq!(
            reported,
            (expected.0.to_string(), expected.1),
            "request {resolution:?} @ {framerate:?}"
        );
        assert!(
            legs.len() == 3 && legs.iter().all(|caps| caps.contains(expected.2)),
            "request {resolution:?} @ {framerate:?} encodes {legs:?}"
        );
    }
}

/// A filled default must never close the passthrough gate: the gate compares
/// the REQUEST with the camera's modes. This camera's only H.264 mode is no
/// ladder size, so a gate fed the filled default would answer `caps-change`.
#[test]
fn a_filled_default_never_closes_the_passthrough_gate() {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let uvc = camera("/dev/video7", &[("video/x-h264", 1280, 960)]);
    discover(&engine, &[&uvc]);
    let mut params = start("libuvch264");
    params.input_id = Some(uvc.id);
    params.codec = Some(WireVideoCodec::H264);
    params.video_passthrough = Some(VideoPassthrough::On);
    params.bitrate.balancer = BalancerAlgorithm::Adaptive;
    let mut resolved =
        resolve_session_encode(HardwareKind::Rk3588, &params).expect("start resolves");
    resolved.overrides.bitrate_overlay = Some(false);
    assert_eq!(
        engine
            .resolve_passthrough_decision(&params, &resolved, StartOrigin::Operator)
            .expect("on never refuses"),
        PassthroughDecision::Transcode {
            gop_probe_outcome: "skipped",
            gop_probe_ms: None,
            log_reason: "adaptive-active",
        },
        "the static gates passed, so only adaptive bitrate kept it from passthrough"
    );
}
