//! A camera's own H.264/H.265 stream goes out untouched only when the operator
//! asked for it with `video_passthrough: on`. Released CeraUI sends `auto` on
//! every Start and a saved `force` as it is, so neither may stream the camera's
//! own bitrate. No Start carried an overlay request, and the engine read that
//! absence as an overlay to draw, so no Start ever reached passthrough. A
//! passthrough session also reported the request's size, 640x480 when none was
//! saved, instead of what the camera sends.

use std::sync::mpsc;

use super::*;
use cerastream_core::graph::ElementSpec;
use cerastream_core::sources::SourceSpec;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;
use gstreamer_app::AppSink;

use crate::engine::capture_resilience::StartOrigin;
use crate::engine::mic_routes::CaptureRelease;
use crate::engine::probe::observe_gop;

const BOUND: Duration = Duration::from_secs(5);

/// A UVC Start exactly as CeraUI sends one: the wire has no overlay field.
pub(super) fn uvc_start(
    camera: &DiscoveredDevice,
    balancer: &str,
    passthrough: Option<&str>,
) -> StartParams {
    let mut start = serde_json::json!({
        "pipeline": "libuvch264",
        "codec": "h264",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": balancer},
        "audio": {"mode": "none"}
    });
    if let Some(passthrough) = passthrough {
        start["video_passthrough"] = serde_json::json!(passthrough);
    }
    let mut params: StartParams = serde_json::from_value(start).expect("valid start");
    params.input_id = Some(camera.id.clone());
    params
}

/// The camera, the output codec and the fixed bitrate all allow passthrough: only
/// the operator's choice is left to decide it.
#[test]
fn a_start_from_released_ceraui_never_passes_through() {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    for passthrough in [None, Some("auto"), Some("force"), Some("off")] {
        let params = uvc_start(&camera, "fixed", passthrough);
        let resolved =
            resolve_session_encode(HardwareKind::Rk3588, &params).expect("start resolves");
        assert_eq!(
            engine
                .resolve_passthrough_decision(&params, &resolved, StartOrigin::Operator)
                .expect("no mode refuses"),
            PassthroughDecision::Transcode {
                gop_probe_outcome: "skipped",
                gop_probe_ms: None,
                log_reason: "passthrough-off",
            },
            "{passthrough:?} re-encodes at the fixed bitrate without probing the camera"
        );
    }
}

#[test]
fn a_start_without_an_overlay_field_passes_the_static_passthrough_gates() {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    // Adaptive bitrate is the one gate after the static ones that needs no probe.
    let params = uvc_start(&camera, "adaptive", Some("on"));
    let resolved = resolve_session_encode(HardwareKind::Rk3588, &params).expect("start resolves");
    assert_eq!(
        engine
            .resolve_passthrough_decision(&params, &resolved, StartOrigin::Operator)
            .expect("on never refuses"),
        PassthroughDecision::Transcode {
            gop_probe_outcome: "skipped",
            gop_probe_ms: None,
            log_reason: "adaptive-active",
        },
        "every static gate passed, so only adaptive bitrate kept it from passthrough"
    );
}

/// The capture legs open the family the operator picked, so the probe must too:
/// opening this camera's H.264 side would also take away the node MJPEG needs.
#[test]
fn a_start_in_mjpeg_mode_never_probes_the_cameras_h264() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    let mut params = uvc_start(&camera, "fixed", Some("on"));
    params.input_mode = Some(CaptureDeviceKind::Mjpeg);
    let resolved = resolve_session_encode(HardwareKind::Rk3588, &params).expect("start resolves");
    assert_eq!(
        engine
            .resolve_passthrough_decision(&params, &resolved, StartOrigin::Operator)
            .expect("on never refuses"),
        PassthroughDecision::Transcode {
            gop_probe_outcome: "skipped",
            gop_probe_ms: None,
            log_reason: "not-compressed",
        }
    );
}

fn keyframe_pipeline() -> (gst::Pipeline, AppSink) {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", 60i32)
        .build()
        .unwrap();
    let raw = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "I420")
                .field("width", 852i32)
                .field("height", 480i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .unwrap();
    let encoder = gst::ElementFactory::make("x264enc")
        .property_from_str("tune", "zerolatency")
        .property("key-int-max", 10u32)
        .build()
        .unwrap();
    let parser = gst::ElementFactory::make("h264parse").build().unwrap();
    let sink = AppSink::builder().sync(false).build();
    let chain = [&source, &raw, &encoder, &parser, sink.upcast_ref()];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    (pipeline, sink)
}

#[test]
fn the_gop_probe_measures_the_mode_the_camera_sends() {
    let (pipeline, sink) = keyframe_pipeline();
    let probe = observe_gop(&pipeline, sink, Instant::now(), None).expect("probe runs");
    let GopProbe::Eligible { mode, .. } = probe else {
        panic!("a keyframe every 10 frames at 30 fps is eligible: {probe:?}");
    };
    assert_eq!(mode, Some((852, 480, 30.0)));
}

mod slow_close {
    use super::*;

    /// Signals its close, then holds it until the test releases it.
    #[derive(Default)]
    pub struct Camera {
        pub(super) hold: parking_lot::Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamPassthroughSlowCloseCamera";
        type Type = super::SlowCloseCamera;
        type ParentType = gst::Element;
    }
    impl ObjectImpl for Camera {}
    impl GstObjectImpl for Camera {}
    impl ElementImpl for Camera {
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToNull {
                let hold = self.hold.lock().take();
                if let Some((entered, release)) = hold {
                    entered.send(()).unwrap();
                    let _ = release.recv_timeout(BOUND);
                }
            }
            self.parent_change_state(step)
        }
    }
}

glib::wrapper! {
    pub struct SlowCloseCamera(ObjectSubclass<slow_close::Camera>)
        @extends gst::Element, gst::Object;
}

/// The camera does not confirm its close within `RELEASE_WAIT` after the GOP
/// probe. The Start re-encodes as it did before the probe existed, once the close
/// lands, instead of failing.
#[test]
fn a_camera_slow_to_close_after_the_probe_falls_back_to_re_encoding() {
    let (pipeline, sink) = keyframe_pipeline();
    let camera: SlowCloseCamera = glib::Object::new();
    pipeline.add(&camera).unwrap();
    let (entered, closing) = mpsc::channel();
    let (release, held) = mpsc::channel();
    *camera.imp().hold.lock() = Some((entered, held));
    let owner = Arc::new(CaptureRelease::building(Instant::now() + BOUND, None));
    let (settling, waiting) = mpsc::channel();
    owner.on_settle(settling);

    let probe = std::thread::spawn({
        let owner = Arc::clone(&owner);
        move || observe_gop(&pipeline, sink, Instant::now(), Some(&owner))
    });
    closing
        .recv_timeout(BOUND)
        .expect("the probe closes the camera");
    waiting
        .recv_timeout(BOUND)
        .expect("an unconfirmed close is waited for, not refused");
    release.send(()).unwrap();
    let probe = probe.join().unwrap();

    let Ok(GopProbe::ReleaseLate { duration_ms }) = probe else {
        panic!("expected a late release, got {probe:?}");
    };
    assert!(owner.can_open(), "the camera is free for the re-encode");
    assert_eq!(
        decide_passthrough(VideoPassthrough::On, false, Ok(uvc_h264()), || probe
            .unwrap()),
        PassthroughDecision::Transcode {
            gop_probe_outcome: "unknown",
            gop_probe_ms: Some(duration_ms),
            log_reason: "camera-close-slow",
        }
    );
}

#[test]
fn a_passthrough_session_reports_the_mode_its_camera_sends() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    let params = uvc_start(&camera, "fixed", Some("on"));
    assert_eq!(
        params.resolution, None,
        "nothing saved: the camera picks its mode"
    );
    let resolved = resolve_session_encode(HardwareKind::Generic, &params).unwrap();
    resolved.probed.set(camera).unwrap();
    // No libuvch264src on a test host: an encoder stands in for the camera.
    let mut encoded = GraphSpec::new();
    encoded.push(
        ElementSpec::new("videotestsrc")
            .with_role(Role::VideoSource)
            .prop("is-live", "true"),
    );
    encoded.push(ElementSpec::caps(
        "video/x-raw,format=I420,width=852,height=480,framerate=30/1",
    ));
    encoded.push(ElementSpec::new("x264enc").prop("tune", "zerolatency"));
    encoded.link(0, 1);
    encoded.link(1, 2);
    let mut source = SourceSpec::build(uvc_h264());
    source.video.as_mut().unwrap().element = 2;
    source.elements = encoded.elements;
    source.links = encoded.links;

    let mut session = engine
        .build_passthrough_session(
            &params,
            &resolved,
            &source,
            (1200, Some((852, 480, 30.0))),
            StartOrigin::Operator,
        )
        .expect("passthrough session builds");
    let encode = session.active_encode();
    let _ = session.pipeline.set_state(gst::State::Null);
    session.teardown();
    assert_eq!(encode.passthrough, Some(true));
    assert_eq!(
        (encode.resolution.as_str(), encode.framerate),
        ("852x480", 30.0),
        "the camera's measured mode, not the request's 640x480 fallback"
    );
}
