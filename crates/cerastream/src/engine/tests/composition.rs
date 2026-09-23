use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, LegNormalization, Overrides, PlatformProfile,
    Resolution, SourceKind, VideoCodec,
};
use cerastream_core::sources::{
    CapsEntry, CapsSummary, DeviceRegistry, DiscoveredDevice, InputKind, NullSink, SourceSpec,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::constants::COMPOSITION_FEATURE;
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::messages::{
    BalancerAlgorithm, BitrateConfig, ConfigChangePhase, SrtConfig, StartParams, StreamState,
};
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::composition::{
    apply_live_change_with, available_with, composition_caps, validate_request_with,
    CompositionProperty,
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
        failover_rate_policy: None,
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
    let secondary_caps = composition_caps(&overrides, "BGRA");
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

/// A capture leg realized directly onto whichever target the caller passes
/// (bypassing the real device probe), mirroring `capture_resilience_tests::
/// realize_fake_playable`'s shape but callable against a `CaptureLegTarget`
/// rather than a bare switch element — the floor is a `CaptureLegTarget::
/// Switch`, exactly like the ordinary program switch, so the SAME splice
/// primitive proves it.
fn splice_fake_leg_onto(
    pipeline: &gstreamer::Pipeline,
    target: &super::capture::CaptureLegTarget,
    index: usize,
) -> super::capture::RealizedCaptureLeg {
    let src = gstreamer::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("videotestsrc is a core element");
    pipeline.add(&src).expect("add fake leg source");
    super::capture::realize_capture_leg_into(
        pipeline,
        target,
        &{
            let mut spec = graph::GraphSpec::new();
            spec.push(graph::ElementSpec::new("videotestsrc").prop("is-live", "true"));
            spec
        },
        index,
    )
    .expect("splice the fake leg onto the target")
}

#[test]
fn the_composition_primary_reaches_sink_0_through_a_black_floor_switch() {
    use super::capture::CaptureLegTarget;
    use super::composition::build_composition_floor_switch;

    // Given a real fallbackswitch standing in for the RK3588-only rgacompositor
    // (todo 7's established precedent — `rgacompositor` is unavailable on this
    // host, see `capture_failover.rs::composition_sessions_build_no_standby_leg`),
    gstreamer::init().expect("GStreamer initializes");
    let pipeline = gstreamer::Pipeline::new();
    let compositor = gstreamer::ElementFactory::make("fallbackswitch")
        .build()
        .expect("fallbackswitch stands in for the RK3588-only rgacompositor here");
    pipeline
        .add(&compositor)
        .expect("add the stand-in compositor");

    // When the floor switch is built in front of it, and the primary splices
    // onto the floor the same way `build_composition_inputs` now does,
    let floor = build_composition_floor_switch(&pipeline, &compositor)
        .expect("the floor switch needs only fallbackswitch, no rgaconvert");
    let primary_leg = splice_fake_leg_onto(&pipeline, &CaptureLegTarget::Switch(floor.clone()), 0);

    // Then the primary's sink pad belongs to the floor, a SEPARATE fallbackswitch
    // — never the compositor's own pad directly,
    let owner = primary_leg
        .sink_pad
        .parent_element()
        .expect("the primary leg feeds a live element");
    assert_eq!(owner, floor);
    assert_ne!(
        owner, compositor,
        "the primary must not splice directly onto the compositor's own pad"
    );

    // and the floor's own output is what reaches the compositor's sink_0.
    let floor_src = floor.static_pad("src").expect("the floor has a src pad");
    let peer = floor_src.peer().expect("the floor is linked downstream");
    assert_eq!(
        peer.parent_element().as_ref(),
        Some(&compositor),
        "the floor's src must feed the compositor, not some other element"
    );
    assert_eq!(peer.name(), "sink_0");
}

#[test]
fn the_floor_leg_carries_the_exact_primary_caps() {
    use super::composition::composition_floor_black_leg_spec;

    // Given the primary's own composition caps for a real session geometry,
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };
    let primary_caps = composition_caps(&overrides, "NV12");

    // When the floor's black leg SHAPE is built from those same caps — pure
    // `ElementSpec` data, so it needs no installed `rgaconvert` to inspect
    // (mirrors how the primary/secondary leg specs above are host-tested
    // through `graph::build_capture_leg` rather than a realized pipeline),
    let spec = composition_floor_black_leg_spec(&primary_caps);

    // Then its factories are exactly the black leg's documented shape, and its
    // capsfilter carries the primary's caps byte-for-byte — the same NV12
    // DMA-BUF surface, so a switch between them is never a renegotiation.
    assert_eq!(
        spec.elements
            .iter()
            .map(|element| element.factory.as_str())
            .collect::<Vec<_>>(),
        ["videotestsrc", "rgaconvert", "capsfilter"]
    );
    let source = &spec.elements[0];
    assert_eq!(source.prop_value("pattern"), Some("black"));
    assert_eq!(source.prop_value("is-live"), Some("true"));
    let caps_element = &spec.elements[2];
    assert_eq!(caps_element.prop_value("caps"), Some(primary_caps.as_str()));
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
        source_mode: None,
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
        source_mode: None,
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
fn composition_capture_status_is_degraded_only_while_the_floor_is_active() {
    // Given a composition session, its own `capture` block (todo 11) —
    // `capture_state.rs`'s `capture_status` reports nothing for composition,
    // by design, so this is what reaches `active_encode.capture` instead
    // (`reporting.rs`'s `capture_status().or_else(composition_capture_status)`).
    gstreamer::init().expect("GStreamer initializes");
    let mut session = super::Session::fake(Arc::new(StubTransport));
    session.mode = super::SessionMode::Composition;
    session.composition = Some(super::composition::CompositionSession::new(
        gstreamer::ElementFactory::make("identity")
            .build()
            .expect("stand-in compositor"),
        "/dev/video0".to_string(),
        composition("/dev/video1", CompositionLayout::PipTopRight),
    ));

    // When the floor is inactive, then the composition block reports Normal,
    assert_eq!(
        session
            .composition_capture_status()
            .expect("composition capture block")
            .state,
        cerastream_ipc::events::CaptureState::Normal
    );

    session.degraded_inputs.push("/dev/video1".into());
    assert_eq!(
        session
            .composition_capture_status()
            .expect("secondary-degraded composition capture block")
            .state,
        cerastream_ipc::events::CaptureState::Degraded
    );
    session.degraded_inputs.clear();

    // and once the primary loss latches the floor active, it reports Degraded.
    session
        .composition
        .as_mut()
        .expect("composition")
        .mark_floor_active(Instant::now());
    assert_eq!(
        session
            .composition_capture_status()
            .expect("composition capture block")
            .state,
        cerastream_ipc::events::CaptureState::Degraded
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

/// The board's real Logitech BRIO ladder as the engine CACHES it. Its 4K MJPEG
/// modes are absent on purpose: v4l2 advertises them as `width={4096,3840}`, and
/// a scalar `CapsEntry::width` cannot hold a list, so discovery contributes no
/// 3840x2160 entry at all. Inventing one here would test a device the engine
/// never sees.
fn brio_like(id: &str) -> DiscoveredDevice {
    DiscoveredDevice::video("Logitech BRIO", id).with_caps_entries(vec![
        CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("60/1")
            .framerate("30/1")
            .framerate("24/1")
            .framerate("15/2"),
        CapsEntry::new("image/jpeg")
            .dims(1280, 720)
            .framerate("60/1")
            .framerate("30/1"),
    ])
}

fn session(resolution: Resolution, framerate: Framerate) -> Overrides {
    Overrides {
        resolution: Some(resolution),
        framerate: Some(framerate),
        ..Overrides::default()
    }
}

/// The caps string the SOURCE capsfilter directly downstream of the capture
/// element carries — the constraint `v4l2src` is actually asked to satisfy, and
/// the one a resolved-`InputKind` assertion cannot see.
fn source_caps(device: &DiscoveredDevice, overrides: &Overrides) -> String {
    let kind = super::capture::resolve_input_kind(
        super::capture::CaptureIntent::Auto,
        device,
        overrides,
        VideoCodec::H265,
    )
    .expect("the BRIO-like fixture resolves a capture family");
    let spec = SourceSpec::build(kind);
    spec.elements
        .iter()
        .find(|element| element.factory == "capsfilter")
        .and_then(|element| {
            element
                .props
                .iter()
                .find(|(key, _)| key == "caps")
                .map(|(_, value)| value.clone())
        })
        .expect("an MJPEG source leg carries a source capsfilter")
}

#[test]
fn a_secondary_whose_ladder_lacks_the_session_rate_is_asked_for_the_best_rate_it_advertises() {
    // Given a secondary advertising no 59.94 mode at any geometry (the board's BRIO),
    let device = brio_like("/dev/video1");
    for (resolution, expected) in [
        (Resolution::P2160, "framerate=30/1"),
        // 1080p advertises 60/1 and 120/1, but BOTH exceed 59.94: the ceiling
        // must never pick a rate above the session's.
        (Resolution::P1080, "framerate=30/1"),
    ] {
        let overrides = session(resolution, Framerate::F5994);
        // When the composition secondary's source rate is resolved,
        let secondary = Overrides {
            framerate: super::composition::secondary_source_framerate(&device, &overrides),
            ..overrides.clone()
        };
        // Then the SOURCE capsfilter asks for a rate the device really has.
        let caps = source_caps(&device, &secondary);
        assert!(
            caps.contains(expected),
            "{resolution:?}: expected {expected} in {caps}"
        );
        assert!(
            !caps.contains("60000/1001"),
            "{resolution:?}: the unadvertised session rate must not reach the source: {caps}"
        );
        // …and the pre-fix behaviour is what the mutation control restores.
        assert!(source_caps(&device, &overrides).contains("framerate=60000/1001"));
    }
}

#[test]
fn a_secondary_that_advertises_the_session_rate_is_asked_for_exactly_that_rate() {
    // Given a secondary that DOES advertise the session's exact fraction,
    let device =
        DiscoveredDevice::video("Capable", "/dev/video1").with_caps_entries(vec![CapsEntry::new(
            "image/jpeg",
        )
        .dims(1920, 1080)
        .framerate("60000/1001")
        .framerate("30/1")]);
    let overrides = session(Resolution::P1080, Framerate::F5994);
    // When its source rate is resolved,
    let chosen = super::composition::secondary_source_framerate(&device, &overrides);
    // Then nothing changes: the session rate is a ceiling it already meets.
    assert_eq!(chosen, Some(Framerate::F5994));
    assert_eq!(
        source_caps(
            &device,
            &Overrides {
                framerate: chosen,
                ..overrides.clone()
            }
        ),
        source_caps(&device, &overrides),
        "a device advertising the session rate must get byte-identical source caps"
    );
}

#[test]
fn a_secondary_advertising_nothing_usable_keeps_the_session_rate_and_its_honest_refusal() {
    let overrides = session(Resolution::P2160, Framerate::F5994);
    for device in [
        // No caps entries at all (a libuvc-held or freshly-added device).
        DiscoveredDevice::video("Unknown", "/dev/video1"),
        // Rates this engine cannot spell, at no matching geometry either.
        DiscoveredDevice::video("Odd", "/dev/video1").with_caps_entries(vec![CapsEntry::new(
            "image/jpeg",
        )
        .dims(3840, 2160)
        .framerate("24/1")
        .framerate("15/2")]),
    ] {
        assert_eq!(
            super::composition::secondary_source_framerate(&device, &overrides),
            Some(Framerate::F5994),
            "an unusable ladder must keep the session rate: {}",
            device.display_name
        );
    }
}

#[test]
fn the_secondary_rate_ceiling_never_outranks_the_primarys_own_caps() {
    // Given the session geometry and rate the PRIMARY and the program pin share,
    let overrides = session(Resolution::P2160, Framerate::F5994);
    let device = brio_like("/dev/video1");
    // When the secondary's source rate is lowered to what its camera can produce,
    let _ = super::composition::secondary_source_framerate(&device, &overrides);
    // Then the primary caps and the pinned compositor output are untouched —
    // letting either float is the recorded RK3588 VEPU580 hang.
    let primary = composition_caps(&overrides, "NV12");
    assert!(primary.contains("framerate=60000/1001"));
    assert!(primary.contains("width=3840,height=2160"));
}

#[test]
fn a_ladder_that_cannot_spell_the_session_geometry_is_still_judged_device_wide() {
    // Given the board's real BRIO, whose cached ladder holds NO 3840x2160 entry,
    let device = brio_like("/dev/video1");
    assert!(
        !device
            .caps_entries
            .iter()
            .any(|entry| entry.width == Some(3840)),
        "the fixture must model the missing 4K entry, or this proves nothing"
    );
    // When the secondary's source rate is resolved at that geometry,
    let chosen = super::composition::secondary_source_framerate(
        &device,
        &session(Resolution::P2160, Framerate::F5994),
    );
    // Then the device's own ladder still answers, instead of reinstating the pin.
    assert_eq!(chosen, Some(Framerate::F30));
}
