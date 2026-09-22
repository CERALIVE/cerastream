use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;

use cerastream_core::config::Config;
use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, LegNormalization, Overrides, PlatformProfile,
    Resolution, SourceKind, VideoCodec,
};
use cerastream_core::sources::{
    CapsSummary, DeviceRegistry, DiscoveredDevice, InputKind, NullSink, SourceSpec,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::constants::COMPOSITION_FEATURE;
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::messages::{
    BalancerAlgorithm, BitrateConfig, ConfigChangePhase, SrtConfig, StartParams, StreamState,
};
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use parking_lot::Mutex;

use super::composition::{
    apply_live_change_with, available_with, composition_caps, composition_secondary_caps,
    validate_request_with, CompositionProperty, COMPOSITOR_PIXEL_FORMAT, SECONDARY_FRAMERATE_RANGE,
};
use super::{advertised_features, build_composition_tail_spec, build_encode_tail_spec, Engine};

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _config: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

fn composition(secondary_input_id: &str, layout: CompositionLayout) -> CompositionConfig {
    CompositionConfig {
        secondary_input_id: secondary_input_id.to_string(),
        layout,
        alpha: Some(0.65),
    }
}

fn start_params(composition: CompositionConfig) -> StartParams {
    StartParams {
        pipeline: "hdmi".to_string(),
        srt: SrtConfig {
            host: "127.0.0.1".to_string(),
            port: 9000,
            streamid: None,
            latency_ms: 200,
            latency_max_ms: None,
            reduced_packet_size: None,
            fec: None,
            receiver_supports_fec: false,
        },
        bitrate: BitrateConfig {
            min_bitrate: 500,
            max_bitrate: 6000,
            balancer: BalancerAlgorithm::Adaptive,
        },
        input_id: None,
        codec: None,
        resolution: None,
        framerate: None,
        audio: None,
        video_passthrough: None,
        input_mode: None,
        composition: Some(composition),
    }
}

fn capture_cause(error: EngineError) -> CaptureCause {
    match error {
        EngineError::CaptureUnavailable {
            mut capture_causes, ..
        } => {
            assert_eq!(capture_causes.len(), 1);
            capture_causes.remove(0).cause
        }
        other => panic!("expected typed capture refusal, got {other:?}"),
    }
}

#[test]
fn composition_session_graph_has_two_normalized_legs_and_the_unchanged_encode_tail() {
    // Given the same SourceSpec -> build_capture_leg machinery used by ordinary capture,
    let overrides = Overrides::default();
    let primary_caps = composition_caps(&overrides, "NV12");
    let secondary_caps = composition_secondary_caps(&overrides);
    let primary = graph::build_capture_leg(
        &SourceSpec::build(InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        }),
        None,
        &LegNormalization {
            converter: "rgaconvert",
            converter_properties: &[],
            source_io_mode: Some("dmabuf"),
            out_caps: &primary_caps,
        },
    );
    let secondary = graph::build_capture_leg(
        &SourceSpec::build(InputKind::Camlink {
            device: Some("/dev/video1".to_string()),
        }),
        None,
        &LegNormalization {
            converter: "rgaconvert",
            converter_properties: &[],
            source_io_mode: Some("dmabuf"),
            out_caps: &secondary_caps,
        },
    );
    let base = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::H264, AudioCodec::Aac),
        &overrides,
    )
    .expect("RK3588 H.264 base graph");

    // When composition selects the input element for the existing encode tail,
    let tail = build_composition_tail_spec(
        &base,
        VideoCodec::H264,
        CompositionLayout::PipTopRight,
        &overrides,
    )
    .expect("composition encode tail");

    // Then both capture legs keep the shared builder and meet rgacompositor's real pad caps,
    for (leg, format) in [(&primary, "NV12"), (&secondary, "BGRA")] {
        assert_eq!(leg.factories().get("rgaconvert"), Some(&1));
        assert!(!leg.factories().contains_key("videoconvert"));
        assert!(leg.elements.iter().any(|element| {
            element
                .prop_value("caps")
                .is_some_and(|caps| caps.contains("memory:DMABuf") && caps.contains(format))
        }));
    }
    // and the compositor's output is pinned before it feeds the same
    // queue -> encoder -> parser -> mux -> appsink tail.
    assert_eq!(tail.elements[0].factory, "rgacompositor");
    assert_eq!(tail.elements[0].prop_value("layout"), Some("pip-top-right"));
    assert_eq!(
        tail.elements
            .iter()
            .map(|element| element.factory.as_str())
            .collect::<Vec<_>>(),
        [
            "rgacompositor",
            "capsfilter",
            "queue",
            "mpph264enc",
            "h264parse",
            "mpegtsmux",
            "appsink",
        ]
    );
}

fn composition_tail_for(overrides: &Overrides) -> graph::GraphSpec {
    let base = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        overrides,
    )
    .expect("RK3588 H.265 base graph");
    build_composition_tail_spec(
        &base,
        VideoCodec::H265,
        CompositionLayout::PipTopRight,
        overrides,
    )
    .expect("composition encode tail")
}

fn pinned_program_caps(tail: &graph::GraphSpec) -> String {
    let compositor = tail
        .elements
        .iter()
        .position(|element| element.factory == "rgacompositor")
        .expect("compositor in the composition tail");
    let pinned = tail
        .links
        .iter()
        .find(|link| link.from == compositor)
        .expect("the compositor is linked downstream")
        .to;
    let element = &tail.elements[pinned];
    assert_eq!(
        element.factory, "capsfilter",
        "the compositor must feed a capsfilter, not {}",
        element.factory
    );
    element
        .prop_value("caps")
        .expect("the pin carries caps")
        .to_string()
}

#[test]
fn the_compositor_output_is_pinned_to_the_session_geometry() {
    // Given a 1920x1080@30 composition session,
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };

    // When the composition encode tail is assembled,
    let tail = composition_tail_for(&overrides);

    // Then rgacompositor's own output carries the session geometry, so the
    // aggregator cannot fixate down to its 96x64 pad-template minimum and hand
    // the VEPU580 a frame size its H.265 task never completes on.
    let caps = pinned_program_caps(&tail);
    assert!(caps.contains("width=1920"), "{caps}");
    assert!(caps.contains("height=1080"), "{caps}");
    assert!(caps.contains("framerate=30/1"), "{caps}");
    assert!(caps.contains("format=NV12"), "{caps}");
    assert!(caps.contains("memory:DMABuf"), "{caps}");
}

#[test]
fn the_pinned_program_caps_follow_the_requested_geometry() {
    // Given two different requested geometries,
    let hd = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };
    let sd = Overrides {
        resolution: Some(Resolution::P720),
        framerate: Some(Framerate::F60),
        ..Overrides::default()
    };

    // When each composition tail is assembled,
    let hd_caps = pinned_program_caps(&composition_tail_for(&hd));
    let sd_caps = pinned_program_caps(&composition_tail_for(&sd));

    // Then the pin tracks the request rather than a baked constant.
    assert_ne!(hd_caps, sd_caps);
    assert!(sd_caps.contains("width=1280"), "{sd_caps}");
    assert!(sd_caps.contains("height=720"), "{sd_caps}");
    assert!(sd_caps.contains("framerate=60/1"), "{sd_caps}");
}

#[test]
fn the_pinned_program_caps_are_the_primary_legs_own_caps() {
    // Given a composition session,
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };

    // When the program pin and the primary leg caps are both derived,
    let pinned = pinned_program_caps(&composition_tail_for(&overrides));

    // Then they are byte-identical: the compositor's accumulator and its output
    // are one surface, and a drift between them is a renegotiation per frame.
    assert_eq!(pinned, composition_caps(&overrides, "NV12"));
}

#[test]
fn the_switching_tail_pins_nothing_between_the_switch_and_the_encoder() {
    // Given the same requested geometry on the switching path,
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };
    let base = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &overrides,
    )
    .expect("RK3588 H.265 base graph");

    // When the switching encode tail is assembled,
    let tail = build_encode_tail_spec(&base, VideoCodec::H265).expect("encode tail");

    // Then it is byte-unchanged: fallbackswitch forwards the selected leg's
    // already-pinned caps and invents none of its own, so a pin there would be
    // a behaviour change on the proven path.
    assert_eq!(
        tail.elements
            .iter()
            .map(|element| element.factory.as_str())
            .collect::<Vec<_>>(),
        [
            "fallbackswitch",
            "queue",
            "mpph265enc",
            "h265parse",
            "mpegtsmux",
            "appsink",
        ]
    );
}

#[test]
fn layout_change_writes_live_properties_without_rebinding_or_rebuilding() {
    // Given a running composition whose secondary remains the same,
    let current = composition("secondary-a", CompositionLayout::PipTopRight);
    let next = CompositionConfig {
        layout: CompositionLayout::PbpLeftRight,
        alpha: Some(0.4),
        ..current.clone()
    };
    let writes = RefCell::new(Vec::new());
    let rebinds = RefCell::new(Vec::new());

    // When change-config applies the live-only composition delta,
    apply_live_change_with(
        &current,
        &next,
        |write| writes.borrow_mut().push(write),
        |input_id, alpha| {
            rebinds.borrow_mut().push((input_id.to_string(), alpha));
            Ok(())
        },
    )
    .expect("live layout update");

    // Then it reaches only rgacompositor's live element/pad properties; no leg rebind/build runs.
    assert_eq!(
        writes.into_inner(),
        [
            CompositionProperty::Layout(CompositionLayout::PbpLeftRight),
            CompositionProperty::Alpha(0.4),
        ]
    );
    assert!(rebinds.into_inner().is_empty());
}

#[test]
fn change_config_layout_path_keeps_the_live_pipeline_instance() {
    gstreamer::init().expect("GStreamer initializes");
    let current = composition("secondary-a", CompositionLayout::PipTopRight);
    let next = CompositionConfig {
        layout: CompositionLayout::PbpTopBottom,
        alpha: Some(0.35),
        ..current.clone()
    };
    let writes = Arc::new(Mutex::new(Vec::new()));
    let element = gstreamer::ElementFactory::make("identity")
        .build()
        .expect("identity element");
    let transport: Arc<dyn Transport> = Arc::new(StubTransport);
    let mut session = super::Session::fake(transport);
    let pipeline = session.pipeline.clone();
    session.mode = super::SessionMode::Composition;
    session.switch = None;
    session.composition = Some(super::composition::CompositionSession::fake(
        element,
        "primary".to_string(),
        current.clone(),
        Arc::clone(&writes),
    ));
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.current_params = Some(start_params(current));
        inner.session = Some(session);
    }
    let merged = start_params(next.clone());

    let result = engine.run_live_composition_change("cc-live", merged, next.clone());

    assert_eq!(result.phase, ConfigChangePhase::Applied);
    let inner = engine.inner.lock();
    let live = inner.session.as_ref().expect("session stays live");
    assert_eq!(
        live.pipeline, pipeline,
        "the pipeline instance was not rebuilt"
    );
    assert_eq!(
        inner
            .current_params
            .as_ref()
            .and_then(|params| params.composition.as_ref()),
        Some(&next)
    );
    assert_eq!(
        *writes.lock(),
        [
            CompositionProperty::Layout(CompositionLayout::PbpTopBottom),
            CompositionProperty::Alpha(0.35),
        ]
    );
}

#[test]
fn secondary_change_routes_through_the_capture_rebind_seam() {
    // Given a composition delta selecting a different secondary device,
    let current = composition("secondary-a", CompositionLayout::PipTopLeft);
    let next = CompositionConfig {
        secondary_input_id: "secondary-b".to_string(),
        layout: CompositionLayout::PipBottomLeft,
        alpha: Some(0.25),
    };
    let writes = RefCell::new(Vec::new());
    let rebinds = RefCell::new(Vec::new());

    // When the live delta is applied,
    apply_live_change_with(
        &current,
        &next,
        |write| writes.borrow_mut().push(write),
        |input_id, alpha| {
            rebinds.borrow_mut().push((input_id.to_string(), alpha));
            Ok(())
        },
    )
    .expect("secondary rebind");

    // Then the existing capture rebind callback owns the source replacement.
    assert_eq!(
        rebinds.into_inner(),
        [("secondary-b".to_string(), Some(0.25))]
    );
    assert_eq!(
        writes.into_inner(),
        [
            CompositionProperty::Layout(CompositionLayout::PipBottomLeft),
            CompositionProperty::Alpha(0.25),
        ]
    );
}

#[test]
fn composition_refusals_are_typed_for_backend_and_secondary_absence() {
    let primary = DiscoveredDevice::video("HDMI-RX", "/dev/video0");
    let config = composition("/dev/video1", CompositionLayout::PipBottomRight);

    let unsupported = validate_request_with(
        HardwareKind::Rk3588,
        Some("/dev/video0"),
        &config,
        std::slice::from_ref(&primary),
        false,
    )
    .expect_err("a failed READY trial must refuse composition");
    assert_eq!(
        capture_cause(unsupported),
        CaptureCause::CompositionUnsupported
    );

    let missing_secondary = validate_request_with(
        HardwareKind::Rk3588,
        Some("/dev/video0"),
        &config,
        &[primary],
        true,
    )
    .expect_err("an unknown secondary id must fail before graph mutation");
    assert_eq!(
        capture_cause(missing_secondary),
        CaptureCause::SecondaryUnavailable
    );

    let duplicate = validate_request_with(
        HardwareKind::Rk3588,
        Some("/dev/video0"),
        &composition("/dev/video0", CompositionLayout::PipTopLeft),
        &[DiscoveredDevice::video("HDMI-RX", "/dev/video0")],
        true,
    )
    .expect_err("the primary device cannot also be the secondary leg");
    assert_eq!(capture_cause(duplicate), CaptureCause::SecondaryUnavailable);
}

#[test]
fn composition_feature_is_emitted_only_for_an_rk3588_ready_trial() {
    let ready = available_with(HardwareKind::Rk3588, |spec| {
        assert_eq!(spec.factory, "rgacompositor");
        true
    });
    let failed_trial = available_with(HardwareKind::Rk3588, |_| false);
    let wrong_platform = available_with(HardwareKind::Generic, |_| true);

    assert!(advertised_features(false, ready).contains(&COMPOSITION_FEATURE.to_string()));
    assert!(!advertised_features(false, failed_trial).contains(&COMPOSITION_FEATURE.to_string()));
    assert!(!advertised_features(false, wrong_platform).contains(&COMPOSITION_FEATURE.to_string()));

    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    seed_inventory(
        &engine,
        vec![
            video("/dev/video0", "video/x-raw"),
            video("/dev/video1", "image/jpeg"),
        ],
    );
    let capable = engine
        .capabilities_with_composition_for_test(true)
        .expect("capabilities with fake READY backend");
    let incapable = engine
        .capabilities_with_composition_for_test(false)
        .expect("capabilities with failed READY backend");
    assert!(capable
        .features
        .expect("features")
        .contains(&COMPOSITION_FEATURE.to_string()));
    assert!(!incapable
        .features
        .expect("features")
        .contains(&COMPOSITION_FEATURE.to_string()));
}

fn video(id: &str, media_type: &str) -> DiscoveredDevice {
    DiscoveredDevice::video("Capture", id)
        .with_caps(CapsSummary {
            media_types: vec![media_type.to_string()],
            ..CapsSummary::default()
        })
        .with_hints(cerastream_core::sources::PlatformHints {
            driver: (media_type == "video/x-raw").then(|| "snps_hdmirx".into()),
            ..Default::default()
        })
}

fn seed_inventory(engine: &Engine, devices: Vec<DiscoveredDevice>) {
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for device in devices {
        registry.observe_added(device, now);
    }
    registry.flush(now);
    *engine.device_registry.lock().expect("registry lock") = registry;
}

fn composition_offered(engine: &Engine) -> bool {
    engine
        .capabilities_with_composition_for_test(true)
        .expect("capabilities with successful backend trial")
        .features
        .expect("features")
        .iter()
        .any(|feature| feature == COMPOSITION_FEATURE)
}

#[test]
fn composition_is_withheld_when_inventory_has_no_eligible_pair() {
    // Given a working RK3588 backend but no two resolvable video IDs,
    for inventory in [
        vec![],
        vec![
            video("/dev/video0", "image/jpeg"),
            video("/dev/video9", "video/x-raw").with_hints(Default::default()),
        ],
        vec![video("/dev/video0", "video/x-raw")],
        vec![
            video("/dev/video0", "video/x-raw"),
            DiscoveredDevice::audio("Onboard", "hw:0"),
        ],
        vec![
            video("/dev/video0", "video/x-raw"),
            video("/dev/video1", "video/x-vp9"),
        ],
        vec![
            video("/dev/video0", "video/x-raw"),
            DiscoveredDevice::video("Metadata", "/dev/video1"),
        ],
        vec![
            video("/dev/video0", "video/x-raw"),
            video("/dev/video0", "image/jpeg"),
        ],
    ] {
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        seed_inventory(&engine, inventory);
        // When the capability report is requested, then no composition is offered.
        assert!(
            !composition_offered(&engine),
            "ineligible inventory must not offer composition: {:?}",
            engine.list_devices_result()
        );
    }
}

#[test]
fn composition_is_offered_when_two_eligible_devices_are_present_without_ready_samples() {
    // Given each Auto-resolvable family, with no current mode/sample evidence,
    for media_type in ["video/x-raw", "image/jpeg", "video/x-h264", "video/x-h265"] {
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        seed_inventory(
            &engine,
            vec![
                video("/dev/video0", "video/x-raw"),
                video("/dev/video1", media_type),
            ],
        );
        // When capabilities are read, then presence is sufficient; readiness is a later probe.
        assert!(
            composition_offered(&engine),
            "resolvable family {media_type}"
        );
    }
}

#[test]
fn composition_counts_session_held_devices_like_list_devices() {
    // Given a libuvc-held camera absent from the registry and a raw peer,
    gstreamer::init().expect("GStreamer initializes");
    let camera = video("/dev/video1", "video/x-h264");
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    seed_inventory(&engine, vec![video("/dev/video0", "video/x-raw")]);
    let mut session = super::Session::fake(Arc::new(StubTransport));
    session.legs.push(super::Leg {
        id: camera.id.clone(),
        sink_pad: gstreamer::Pad::builder(gstreamer::PadDirection::Sink).build(),
        elements: vec![],
        is_capture: true,
        held_device: Some(Box::new(camera)),
    });
    engine.inner.lock().session = Some(session);
    // When both reports read presence, then the held camera counts in both.
    assert_eq!(engine.list_devices_result().devices.len(), 2);
    assert!(composition_offered(&engine));
}

#[test]
fn composition_counts_idle_preview_held_devices_like_list_devices() {
    use crate::engine::preview_leg::IdleBuildOutcome;
    use cerastream_core::preview::{IdlePreviewPipeline, LegControl as _};

    // Given an idle preview holding the second camera through the real director,
    gstreamer::init().expect("GStreamer initializes");
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    seed_inventory(&engine, vec![video("/dev/video0", "video/x-raw")]);
    let mut spec = graph::GraphSpec::new();
    let source = spec.push(graph::ElementSpec::new("videotestsrc").prop("is-live", "true"));
    let sink =
        spec.push(graph::ElementSpec::new("appsink").named("appsink", graph::Role::ProgramSink));
    spec.link(source, sink);
    let pipeline = IdlePreviewPipeline::realize(&spec).expect("idle fixture");
    let slot = std::sync::Mutex::new(Some(pipeline));
    engine.preview_leg.set_idle_builder(Box::new(move |_| {
        IdleBuildOutcome::Built(
            slot.lock().expect("slot").take().expect("built once"),
            Some(Box::new(video("/dev/video1", "video/x-h264"))),
        )
    }));
    engine.preview_leg.activate(Some("/dev/video1"));
    // When both reports read presence, then the preview-held camera counts in both.
    assert_eq!(engine.list_devices_result().devices.len(), 2);
    assert!(composition_offered(&engine));
    engine.preview_leg.deactivate();
    assert!(
        !composition_offered(&engine),
        "released and absent is no longer present"
    );
}

#[test]
fn composition_does_not_count_a_registry_and_held_duplicate_as_a_pair() {
    // Given one eligible device reported both by discovery and a session hold,
    gstreamer::init().expect("GStreamer initializes");
    let camera = video("/dev/video1", "video/x-h264");
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    seed_inventory(&engine, vec![camera.clone()]);
    let mut session = super::Session::fake(Arc::new(StubTransport));
    session.legs.push(super::Leg {
        id: camera.id.clone(),
        sink_pad: gstreamer::Pad::builder(gstreamer::PadDirection::Sink).build(),
        elements: vec![],
        is_capture: true,
        held_device: Some(Box::new(camera)),
    });
    engine.inner.lock().session = Some(session);
    // When capabilities are read, then one ID is still only one input.
    assert_eq!(engine.list_devices_result().devices.len(), 1);
    assert!(!composition_offered(&engine));
}

#[test]
fn composition_stays_offered_while_an_active_session_has_a_degraded_secondary() {
    // Given a running composition whose secondary has physically disappeared,
    gstreamer::init().expect("GStreamer initializes");
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    seed_inventory(&engine, vec![video("/dev/video0", "video/x-raw")]);
    let mut session = super::Session::fake(Arc::new(StubTransport));
    session.mode = super::SessionMode::Composition;
    session.composition = Some(super::composition::CompositionSession::new(
        gstreamer::ElementFactory::make("identity")
            .build()
            .expect("stand-in compositor"),
        "/dev/video0".to_string(),
        composition("/dev/video1", CompositionLayout::PipTopRight),
    ));
    session.degraded_inputs.push("/dev/video1".to_string());
    engine.inner.lock().session = Some(session);
    // When capabilities are read, then degradation does not withdraw support or clear health.
    assert!(composition_offered(&engine));
    assert_eq!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .expect("active session")
            .degraded_inputs,
        ["/dev/video1"]
    );
}

#[test]
fn composition_capture_causes_keep_the_exact_hyphenated_wire_tokens() {
    assert_eq!(
        serde_json::to_value(CaptureCause::CompositionUnsupported).expect("serialize"),
        "composition-unsupported"
    );
    assert_eq!(
        serde_json::to_value(CaptureCause::SecondaryUnavailable).expect("serialize"),
        "secondary-unavailable"
    );
}

#[test]
fn the_secondary_leg_opens_its_framerate_while_the_primary_and_the_program_pin_stay_exact() {
    // Given a 4K59.94 session — a rate a webcam's raw capture family may have no
    // mode for at any resolution, which is what refused the PiP leg on the board,
    gst::init().expect("GStreamer initializes for the caps fixture");
    let overrides = Overrides {
        resolution: Some(Resolution::P2160),
        framerate: Some(Framerate::F5994),
        ..Overrides::default()
    };
    let session_rate = Framerate::F5994.fraction();

    // When the two composition legs and the program pin derive their caps,
    let primary = composition_caps(&overrides, COMPOSITOR_PIXEL_FORMAT);
    let secondary = composition_secondary_caps(&overrides);
    let program = pinned_program_caps(&composition_tail_for(&overrides));

    // Then the primary and the program pin still carry the session's exact rate:
    // the primary drives the canonical output timeline, and an unpinned aggregator
    // src pad fixates to its pad-template minimum and reaches the encoder as one.
    assert!(
        primary.contains(&format!("framerate={session_rate},")),
        "{primary}"
    );
    assert_eq!(program, primary);

    // And the secondary asks for the session GEOMETRY but an OPEN rate, so its own
    // v4l2/libuvc negotiation settles on whatever the device can actually produce.
    assert!(secondary.contains("width=3840,height=2160"), "{secondary}");
    assert!(
        !secondary.contains(&format!("framerate={session_rate}")),
        "{secondary}"
    );
    assert!(
        secondary.contains(&format!("framerate={SECONDARY_FRAMERATE_RANGE}")),
        "{secondary}"
    );

    // And GStreamer reads that as a real fraction RANGE spanning both a 30 fps
    // secondary and the 59.94 fps primary — a malformed range would parse as a
    // plain string field and silently constrain nothing.
    let caps = secondary
        .parse::<gst::Caps>()
        .expect("secondary caps parse as real GStreamer caps");
    let field = caps
        .structure(0)
        .expect("secondary caps structure")
        .value("framerate")
        .expect("secondary framerate field")
        .get::<gst::FractionRange>()
        .expect("secondary framerate is a fraction range");
    assert!(field.min() <= gst::Fraction::new(30, 1));
    assert!(field.max() >= gst::Fraction::new(60000, 1001));
}
