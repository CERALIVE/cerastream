//! Real GObject boundaries; the fixture does not render or qualify RGA output.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::graph::{
    self, properties::apply_properties, AudioCodec, ElementSpec, EncodeSpec, GraphSpec, Overrides,
    PlatformProfile, Resolution, SourceKind, VideoCodec,
};
use cerastream_core::sources::{
    CapsSummary, DeviceRegistry, DiscoveredDevice, NullSink, PlatformHints,
};
use cerastream_hal::HardwareKind;
use cerastream_ipc::constants::COMPOSITION_GEOMETRY_FEATURE;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout, CompositionRect};
use gstreamer::{self as gst, glib, prelude::*};
use parking_lot::Mutex;

use super::capture::{realize_capture_leg_into, CaptureLegTarget};
use super::composition::{self, geometry::pad_rectangle};
use super::platform_plan::PlatformPlan;
use super::{build_composition_tail_spec, Engine};

const TRIAL_CASE: &str = "CERASTREAM_COMPOSITION_GEOMETRY_TRIAL_CASE";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "CerastreamGeometryFixtureLayout")]
#[repr(i32)]
pub enum FixtureLayout {
    #[default]
    Preset,
    Custom,
}

mod imp {
    use super::*;
    use gst::subclass::prelude::*;

    #[derive(Default)]
    pub struct GeometryPad {
        pixels: Mutex<[i32; 4]>,
        alpha: Mutex<f64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GeometryPad {
        const NAME: &'static str = "CerastreamGeometryFixturePad";
        type Type = super::GeometryPad;
        type ParentType = gst::Pad;
    }

    impl ObjectImpl for GeometryPad {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPERTIES.get_or_init(|| {
                let mut properties: Vec<_> = ["xpos", "ypos", "width", "height"]
                    .map(|name| glib::ParamSpecInt::builder(name).minimum(0).build())
                    .into_iter()
                    .collect();
                properties.push(
                    glib::ParamSpecDouble::builder("alpha")
                        .minimum(0.0)
                        .maximum(1.0)
                        .default_value(1.0)
                        .build(),
                );
                properties
            })
        }

        fn set_property(&self, id: usize, value: &glib::Value, property: &glib::ParamSpec) {
            if property.name() == "alpha" {
                *self.alpha.lock() = value.get().expect("double alpha");
            } else {
                self.pixels.lock()[id - 1] = value.get().expect("integer pixels");
            }
        }

        fn property(&self, id: usize, property: &glib::ParamSpec) -> glib::Value {
            if property.name() == "alpha" {
                self.alpha.lock().to_value()
            } else {
                self.pixels.lock()[id - 1].to_value()
            }
        }
    }

    impl GstObjectImpl for GeometryPad {}
    impl PadImpl for GeometryPad {}

    #[derive(Default)]
    pub struct CustomCompositor {
        layout: Mutex<FixtureLayout>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for CustomCompositor {
        const NAME: &'static str = "CerastreamGeometryFixtureCompositor";
        type Type = super::CustomCompositor;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for CustomCompositor {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPERTIES.get_or_init(|| {
                vec![glib::ParamSpecEnum::builder::<FixtureLayout>("layout").build()]
            })
        }

        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            *self.layout.lock() = value.get().expect("layout enum");
        }

        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.layout.lock().to_value()
        }
    }

    impl GstObjectImpl for CustomCompositor {}
    impl ElementImpl for CustomCompositor {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(METADATA.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "Geometry fixture",
                    "Generic",
                    "Real property trial fixture",
                    "CeraLive",
                )
            }))
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
            TEMPLATES.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "sink_%u",
                    gst::PadDirection::Sink,
                    gst::PadPresence::Request,
                    &gst::Caps::new_any(),
                )
                .expect("sink template")]
            })
        }

        fn request_new_pad(
            &self,
            template: &gst::PadTemplate,
            name: Option<&str>,
            _: Option<&gst::Caps>,
        ) -> Option<gst::Pad> {
            let name = name.expect("named composition pad");
            let pad = if std::env::var(TRIAL_CASE).as_deref() == Ok("custom_only") {
                gst::Pad::builder_from_template(template).name(name).build()
            } else {
                glib::Object::builder::<super::GeometryPad>()
                    .property("name", name)
                    .property("direction", gst::PadDirection::Sink)
                    .property("template", template)
                    .build()
                    .upcast()
            };
            self.obj().add_pad(&pad).expect("attach requested pad");
            Some(pad)
        }

        fn release_pad(&self, pad: &gst::Pad) {
            self.obj().remove_pad(pad).expect("release requested pad");
        }
    }
}

glib::wrapper! {
    pub struct GeometryPad(ObjectSubclass<imp::GeometryPad>)
        @extends gst::Pad, gst::Object;
}

glib::wrapper! {
    pub struct CustomCompositor(ObjectSubclass<imp::CustomCompositor>)
        @extends gst::Element, gst::Object;
}

#[test]
fn composition_geometry_start_applies_layout_and_pixels_on_real_requested_pads() {
    gst::init().expect("GStreamer");
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        ..Default::default()
    };
    let base = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &overrides,
    )
    .expect("composition base graph");
    let tail = build_composition_tail_spec(
        &base,
        VideoCodec::H265,
        CompositionLayout::Custom,
        &overrides,
    )
    .expect("custom composition tail");
    let compositor: gst::Element = glib::Object::new::<CustomCompositor>().upcast();
    assert_eq!(
        compositor.property::<FixtureLayout>("layout"),
        FixtureLayout::Preset
    );

    apply_properties(&compositor, &tail.elements[0]).expect("production layout application");
    assert_eq!(
        compositor.property::<FixtureLayout>("layout"),
        FixtureLayout::Custom
    );

    let config = CompositionConfig {
        secondary_input_id: "/dev/video1".into(),
        layout: CompositionLayout::Custom,
        alpha: Some(0.65),
        rect: Some(CompositionRect {
            x: 0.333,
            y: 0.125,
            width: 0.5,
            height: 0.5,
        }),
    };
    let pipeline = gst::Pipeline::new();
    pipeline.add(&compositor).expect("compositor fixture");
    for (pad_index, expected) in [(0, [0, 0, 1920, 1080]), (1, [638, 134, 960, 540])] {
        let target = CaptureLegTarget::Compositor {
            element: compositor.clone(),
            pad_index,
            alpha: config.alpha,
            rectangle: pad_rectangle(&config, pad_index, (1920, 1080)),
        };
        let leg = GraphSpec {
            elements: vec![ElementSpec::new("videotestsrc")],
            links: vec![],
        };
        let realized = realize_capture_leg_into(
            &pipeline,
            &target,
            &leg,
            usize::try_from(pad_index).expect("pad index"),
        )
        .expect("production capture realization");
        assert_eq!(
            compositor.static_pad(&format!("sink_{pad_index}")).as_ref(),
            Some(&realized.sink_pad),
        );
        assert_eq!(
            ["xpos", "ypos", "width", "height"].map(|key| realized.sink_pad.property::<i32>(key)),
            expected,
            "actual start pad writes: sink_{pad_index}",
        );
        target.release_pad(&realized.sink_pad);
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("fixture cleanup");
}

#[test]
fn composition_geometry_real_trial_custom_only() {
    check_real_trial("custom_only", false);
}

#[test]
fn composition_geometry_real_trial_xpos_only() {
    check_real_trial("xpos_only", false);
}

#[test]
fn composition_geometry_real_trial_both() {
    check_real_trial("both", true);
}

fn check_real_trial(case: &str, expected_geometry: bool) {
    if std::env::var(TRIAL_CASE).is_err() {
        // Factory aliases stay in isolated children, including under cargo test.
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!(
                "engine::composition_geometry_native_tests::composition_geometry_real_trial_{case}"
            ),
                "--nocapture",
            ])
            .env(TRIAL_CASE, case)
            .output()
            .expect("property trial child");
        assert!(
            output.status.success(),
            "{case}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert_eq!(std::env::var(TRIAL_CASE).as_deref(), Ok(case));
    gst::init().expect("GStreamer");
    let fixture_type = match case {
        "custom_only" | "both" => CustomCompositor::static_type(),
        "xpos_only" => gst::ElementFactory::make("compositor")
            .build()
            .expect("generic compositor")
            .type_(),
        other => panic!("unknown trial case: {other}"),
    };
    gst::Element::register(None, "rgacompositor", gst::Rank::NONE, fixture_type)
        .expect("process-local compositor alias");
    let fixture = gst::ElementFactory::make("rgacompositor")
        .build()
        .expect("trial fixture");
    let pad = fixture.request_pad_simple("sink_0").expect("trial pad");
    assert_eq!(
        fixture.find_property("layout").is_some(),
        case != "xpos_only"
    );
    assert_eq!(pad.find_property("xpos").is_some(), case != "custom_only");
    fixture.release_request_pad(&pad);

    let readiness = composition::readiness(PlatformPlan::new(HardwareKind::Rk3588));
    assert!(readiness.composition, "{case}: READY trial");
    assert_eq!(
        readiness.geometry, expected_geometry,
        "{case}: genuine property trial"
    );

    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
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
    *engine.device_registry.lock().expect("registry") = registry;
    let features = engine
        .capabilities_with_composition_for_test(readiness)
        .expect("capabilities")
        .features
        .expect("features");
    assert_eq!(
        features
            .iter()
            .any(|feature| feature == COMPOSITION_GEOMETRY_FEATURE),
        expected_geometry,
        "{case}: advertised geometry token"
    );
}
