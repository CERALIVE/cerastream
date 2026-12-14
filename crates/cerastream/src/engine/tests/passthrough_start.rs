//! A camera's own H.264/H.265 stream must be able to go out untouched. No Start
//! carries an overlay request, and the engine read that absence as an overlay to
//! draw, so no Start ever reached passthrough: Force refused `overlay-enabled`
//! and Auto transcoded. A passthrough session also reported the request's size,
//! 640x480 when none was saved, instead of what the camera sends.

use super::*;
use cerastream_core::graph::ElementSpec;
use cerastream_core::sources::SourceSpec;
use gstreamer_app::AppSink;

use crate::engine::capture_resilience::StartOrigin;
use crate::engine::probe::observe_gop;

/// A UVC Start exactly as CeraUI sends one: the wire has no overlay field.
fn uvc_start(camera: &DiscoveredDevice, balancer: &str) -> StartParams {
    let mut params: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline": "libuvch264",
        "codec": "h264",
        "video_passthrough": "auto",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": balancer},
        "audio": {"mode": "none"}
    }))
    .expect("valid start");
    params.input_id = Some(camera.id.clone());
    params
}

#[test]
fn a_start_without_an_overlay_field_passes_the_static_passthrough_gates() {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    // Adaptive bitrate is the one gate after the static ones that needs no probe.
    let params = uvc_start(&camera, "adaptive");
    let resolved = resolve_session_encode(HardwareKind::Rk3588, &params).expect("start resolves");
    assert_eq!(
        engine
            .resolve_passthrough_decision(&params, &resolved)
            .expect("auto never refuses"),
        PassthroughDecision::Transcode {
            gop_probe_outcome: "skipped",
            gop_probe_ms: None,
            log_reason: "adaptive-active",
        },
        "every static gate passed, so only adaptive bitrate kept it from passthrough"
    );
}

#[test]
fn the_gop_probe_measures_the_mode_the_camera_sends() {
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

    let probe = observe_gop(&pipeline, sink, Instant::now(), None).expect("probe runs");
    let GopProbe::Eligible { mode, .. } = probe else {
        panic!("a keyframe every 10 frames at 30 fps is eligible: {probe:?}");
    };
    assert_eq!(mode, Some((852, 480, 30.0)));
}

#[test]
fn a_passthrough_session_reports_the_mode_its_camera_sends() {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let camera = dual_codec_device();
    *engine.device_registry_guard() = registry_with(camera.clone());
    let params = uvc_start(&camera, "fixed");
    assert_eq!(
        params.resolution, None,
        "nothing saved: the camera picks its mode"
    );
    let resolved = resolve_session_encode(HardwareKind::Generic, &params).unwrap();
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
