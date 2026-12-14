use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout, CompositionRect};

use super::composition::validate_geometry_support;
use std::sync::Arc;

use cerastream_core::config::Config;
use cerastream_core::sources::{
    CapsSummary, DeviceRegistry, DiscoveredDevice, NullSink, PlatformHints,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::constants::COMPOSITION_GEOMETRY_FEATURE;
use cerastream_ipc::messages::{ConfigChangePhase, StartParams, StreamState};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use parking_lot::Mutex;

use super::composition::geometry::{pad_rectangle, PixelRect};
use super::composition::{CompositionProperty, CompositionReadiness, CompositionSession};
use super::{Engine, Session, SessionMode};

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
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

fn custom(rect: Option<CompositionRect>) -> CompositionConfig {
    CompositionConfig {
        secondary_input_id: "/dev/video1".into(),
        layout: CompositionLayout::Custom,
        alpha: Some(0.65),
        rect,
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> CompositionRect {
    CompositionRect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn composition_geometry_validation_tokens_cover_missing_unexpected_and_range() {
    let valid = rect(0.25, 0.125, 0.5, 0.5);
    let mut cases = vec![
        (custom(None), "composition-rect-missing"),
        (
            CompositionConfig {
                layout: CompositionLayout::PipTopRight,
                ..custom(Some(valid.clone()))
            },
            "composition-rect-unexpected",
        ),
    ];
    for value in [
        rect(-0.01, 0.0, 0.5, 0.5),
        rect(0.0, -0.01, 0.5, 0.5),
        rect(0.6, 0.0, 0.5, 0.5),
        rect(0.0, 0.6, 0.5, 0.5),
        rect(0.0, 0.0, 0.05, 0.5),
        rect(0.0, 0.0, 0.5, 0.05),
        rect(f64::NAN, 0.0, 0.5, 0.5),
        rect(0.0, f64::INFINITY, 0.5, 0.5),
        rect(0.0, 0.0, f64::NAN, 0.5),
        rect(0.0, 0.0, 0.5, f64::NEG_INFINITY),
    ] {
        cases.push((custom(Some(value)), "composition-rect-range"));
    }
    for (config, token) in cases {
        let error = validate_geometry_support(&config).expect_err(token);
        assert!(
            matches!(error, EngineError::ParamsInvalid(ref reason) if reason.starts_with(token)),
            "{config:?}: {error:?}"
        );
    }
    for value in [valid, rect(0.875, 0.875, 0.125, 0.125)] {
        validate_geometry_support(&custom(Some(value))).expect("valid custom rectangle");
    }
}

fn recorded_change(
    current: CompositionConfig,
    next: CompositionConfig,
) -> Vec<CompositionProperty> {
    recorded_change_from(Some("1920x1080"), current, next)
}

/// A live change on a session that encodes 1920x1080, started from a request
/// that named that size or, with `None`, left it to the source default.
fn recorded_change_from(
    resolution: Option<&str>,
    current: CompositionConfig,
    next: CompositionConfig,
) -> Vec<CompositionProperty> {
    gstreamer::init().expect("GStreamer");
    let writes = Arc::new(Mutex::new(Vec::new()));
    let mut session = Session::fake(Arc::new(StubTransport));
    session.encode_resolution = "1920x1080".into();
    let pipeline = session.pipeline.clone();
    session.mode = SessionMode::Composition;
    session.switch = None;
    session.composition = Some(CompositionSession::fake(
        gstreamer::ElementFactory::make("identity")
            .build()
            .expect("recorder stand-in"),
        "/dev/video0".into(),
        current.clone(),
        Arc::clone(&writes),
    ));
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let mut request = serde_json::json!({
        "pipeline": "hdmi",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "fixed"},
        "composition": current
    });
    if let Some(resolution) = resolution {
        request["resolution"] = resolution.into();
    }
    let params: StartParams = serde_json::from_value(request).expect("start params");
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.current_params = Some(params.clone());
        inner.session = Some(session);
    }
    let merged = super::change_policy::merge_delta(
        &params,
        &cerastream_ipc::messages::ChangeConfigParams {
            composition: Some(Some(next.clone())),
            ..Default::default()
        },
    );
    let result =
        engine.run_live_composition_change("geometry", merged.clone(), merged, next.clone());
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("same session");
        assert_eq!(session.pipeline, pipeline);
        assert_eq!(
            session.composition.as_ref().expect("composition").config(),
            &next
        );
        let saved = inner.current_params.as_ref().expect("reconnect params");
        assert_eq!(saved.composition.as_ref(), Some(&next));
        let target = session
            .capture_targets
            .get("/dev/video1")
            .expect("rejoin target");
        match target {
            super::capture::CaptureLegTarget::Compositor { rectangle, .. } => {
                assert_eq!(*rectangle, pad_rectangle(&next, 1, (1920, 1080)));
            }
            super::capture::CaptureLegTarget::Switch(_) => panic!("composition target"),
        }
        match session
            .capture_targets
            .get("/dev/video0")
            .expect("primary rejoin target")
        {
            super::capture::CaptureLegTarget::Compositor { rectangle, .. } => {
                assert_eq!(*rectangle, pad_rectangle(&next, 0, (1920, 1080)));
            }
            super::capture::CaptureLegTarget::Switch(_) => panic!("primary compositor target"),
        }
    }
    drop(engine);
    Arc::try_unwrap(writes)
        .expect("engine released recorder")
        .into_inner()
}

fn apply_write(state: &mut [i32; 4], write: &CompositionProperty) {
    if let CompositionProperty::Rect {
        xpos,
        ypos,
        width,
        height,
        ..
    } = write
    {
        for (slot, value) in state.iter_mut().zip([xpos, ypos, width, height]) {
            if let Some(value) = value {
                *slot = *value;
            }
        }
    }
}

fn assert_inside(state: [i32; 4]) {
    let [x, y, w, h] = state;
    assert!(
        state.iter().all(|v| *v >= 0 && v % 2 == 0),
        "even pixels: {state:?}"
    );
    assert!(
        w >= 2 && h >= 2 && x + w <= 1920 && y + h <= 1080,
        "intermediate rectangle outside frame: {state:?}"
    );
}

#[test]
fn composition_geometry_live_moves_and_resizes_keep_every_intermediate_inside_frame() {
    for (name, old, next, initial, expected) in [
        (
            "right edge",
            rect(0.0, 0.125, 0.75, 0.5),
            rect(0.75, 0.125, 0.25, 0.5),
            [0, 134, 1440, 540],
            [1440, 134, 480, 540],
        ),
        (
            "left edge",
            rect(0.75, 0.125, 0.25, 0.5),
            rect(0.0, 0.125, 0.75, 0.5),
            [1440, 134, 480, 540],
            [0, 134, 1440, 540],
        ),
        (
            "down",
            rect(0.125, 0.0, 0.5, 0.75),
            rect(0.125, 0.75, 0.5, 0.25),
            [240, 0, 960, 810],
            [240, 810, 960, 270],
        ),
        (
            "up",
            rect(0.125, 0.75, 0.5, 0.25),
            rect(0.125, 0.0, 0.5, 0.75),
            [240, 810, 960, 270],
            [240, 0, 960, 810],
        ),
        (
            "grow",
            rect(0.125, 0.125, 0.25, 0.25),
            rect(0.125, 0.125, 0.75, 0.75),
            [240, 134, 480, 270],
            [240, 134, 1440, 810],
        ),
        (
            "shrink",
            rect(0.125, 0.125, 0.75, 0.75),
            rect(0.125, 0.125, 0.25, 0.25),
            [240, 134, 1440, 810],
            [240, 134, 480, 270],
        ),
    ] {
        let writes = recorded_change(custom(Some(old)), custom(Some(next)));
        let mut state = initial;
        let mut count = 0;
        for write in &writes {
            if let CompositionProperty::Rect { pad, .. } = write {
                assert_eq!(*pad, 1, "{name}: primary is unchanged");
                apply_write(&mut state, write);
                assert_inside(state);
                count += 1;
            }
        }
        assert_eq!(count, 6, "{name}: six ordered scalar writes");
        assert_eq!(state, expected, "{name}: final placement");
    }
}

#[test]
fn composition_geometry_preset_to_custom_pins_both_pads_before_layout() {
    let next = custom(Some(rect(0.333, 0.125, 0.5, 0.5)));
    let current = CompositionConfig {
        layout: CompositionLayout::PbpLeftRight,
        rect: None,
        ..next.clone()
    };
    let writes = recorded_change(current, next);
    assert_eq!(writes.len(), 3);
    let mut pads = [[0; 4]; 2];
    for (index, write) in writes.iter().enumerate() {
        match write {
            CompositionProperty::Rect { pad, .. } => {
                apply_write(&mut pads[usize::try_from(*pad).unwrap()], write)
            }
            CompositionProperty::Layout(layout) => {
                assert_eq!(index, 2, "both rectangles must precede custom");
                assert_eq!(*layout, CompositionLayout::Custom);
                assert_eq!(pads, [[0, 0, 1920, 1080], [638, 134, 960, 540]]);
            }
            CompositionProperty::Alpha(_) => panic!("unchanged alpha"),
        }
    }
}

#[test]
fn composition_geometry_live_edit_places_pads_in_the_encoded_frame_without_a_requested_size() {
    let next = custom(Some(rect(0.333, 0.125, 0.5, 0.5)));
    let current = CompositionConfig {
        layout: CompositionLayout::PbpLeftRight,
        rect: None,
        ..next.clone()
    };
    let mut pads = [[0; 4]; 2];
    for write in recorded_change_from(None, current, next) {
        if let CompositionProperty::Rect { pad, .. } = write {
            apply_write(&mut pads[usize::try_from(pad).unwrap()], &write);
        }
    }
    assert_eq!(pads, [[0, 0, 1920, 1080], [638, 134, 960, 540]]);
}

#[test]
fn composition_geometry_custom_to_preset_writes_only_layout() {
    let current = custom(Some(rect(0.25, 0.125, 0.5, 0.5)));
    for layout in [
        CompositionLayout::PipTopRight,
        CompositionLayout::PipTopLeft,
        CompositionLayout::PipBottomRight,
        CompositionLayout::PipBottomLeft,
        CompositionLayout::PbpLeftRight,
        CompositionLayout::PbpTopBottom,
    ] {
        let next = CompositionConfig {
            layout,
            rect: None,
            ..current.clone()
        };
        assert_eq!(
            recorded_change(current.clone(), next),
            [CompositionProperty::Layout(layout)]
        );
    }
}

#[test]
fn composition_geometry_start_pads_use_even_floor_and_full_primary() {
    let config = custom(Some(rect(0.333, 0.125, 0.5, 0.5)));
    assert_eq!(
        pad_rectangle(&config, 0, (1920, 1080)),
        Some(PixelRect([0, 0, 1920, 1080]))
    );
    assert_eq!(
        pad_rectangle(&config, 1, (1920, 1080)),
        Some(PixelRect([638, 134, 960, 540]))
    );
    let preset = CompositionConfig {
        layout: CompositionLayout::PipTopRight,
        rect: None,
        ..config
    };
    assert_eq!(pad_rectangle(&preset, 0, (1920, 1080)), None);
    assert_eq!(pad_rectangle(&preset, 1, (1920, 1080)), None);
}

#[test]
fn composition_geometry_pixel_conversion_clamps_extents_and_keeps_two_pixel_minimum() {
    assert_eq!(
        PixelRect::from_rect(&rect(0.75, 0.75, 0.5, 0.5), (1920, 1080)),
        PixelRect([1440, 810, 480, 270])
    );
    assert_eq!(
        PixelRect::from_rect(&rect(0.0, 0.0, 0.125, 0.125), (2, 2)),
        PixelRect([0, 0, 2, 2])
    );
}

#[test]
fn composition_geometry_feature_requires_both_trials_and_composition_availability() {
    for platform in [HardwareKind::Rk3588, HardwareKind::Generic] {
        for pair in [false, true] {
            for composition in [false, true] {
                for geometry in [false, true] {
                    let engine = Engine::new(Config::default(), platform);
                    let mut registry = DeviceRegistry::with_debounce(
                        std::time::Duration::ZERO,
                        Arc::new(NullSink),
                    );
                    if pair {
                        let now = std::time::Instant::now();
                        for (id, media_type) in [
                            ("/dev/video0", "video/x-raw"),
                            ("/dev/video1", "image/jpeg"),
                        ] {
                            registry.observe_added(
                                DiscoveredDevice::video("Capture", id)
                                    .with_caps(CapsSummary {
                                        media_types: vec![media_type.into()],
                                        ..Default::default()
                                    })
                                    .with_hints(PlatformHints {
                                        driver: Some("snps_hdmirx".into()),
                                        ..Default::default()
                                    }),
                                now,
                            );
                        }
                        registry.flush(now);
                    }
                    *engine.device_registry.lock().unwrap() = registry;
                    let features = engine
                        .capabilities_with_composition_for_test(CompositionReadiness {
                            composition,
                            geometry,
                        })
                        .expect("capabilities")
                        .features
                        .expect("features");
                    assert_eq!(
                        features.iter().any(|f| f == COMPOSITION_GEOMETRY_FEATURE),
                        platform == HardwareKind::Rk3588 && pair && composition && geometry,
                        "{platform:?}, pair={pair}, composition={composition}, geometry={geometry}"
                    );
                }
            }
        }
    }
}
