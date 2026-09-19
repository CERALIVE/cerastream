#![cfg(feature = "gst")]

use cerastream_core::graph::{
    properties::{apply_properties, CheckedPropertyExt},
    ElementSpec, GraphError, PropertyRejection,
};
use gstreamer::{self as gst, glib, prelude::*};

mod imp {
    use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};
    use std::sync::{
        atomic::{AtomicU32, Ordering},
        OnceLock,
    };

    #[derive(Default)]
    pub struct PropertyElement {
        writable: AtomicU32,
        constructed: AtomicU32,
        construct: AtomicU32,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PropertyElement {
        const NAME: &'static str = "CerastreamPropertyWritabilityTest";
        type Type = super::PropertyElement;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for PropertyElement {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| {
                vec![
                    glib::ParamSpecUInt::builder("writable").build(),
                    glib::ParamSpecUInt::builder("construct")
                        .construct()
                        .build(),
                    glib::ParamSpecUInt::builder("constructed")
                        .construct_only()
                        .build(),
                    glib::ParamSpecUInt::builder("read-only")
                        .read_only()
                        .build(),
                    glib::ParamSpecBoxed::builder::<gst::Caps>("caps")
                        .read_only()
                        .build(),
                ]
            })
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            let slot = match pspec.name() {
                "writable" => &self.writable,
                "constructed" => &self.constructed,
                "construct" => &self.construct,
                other => panic!("unexpected write: {other}"),
            };
            slot.store(value.get().expect("uint value"), Ordering::Relaxed);
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "writable" => self.writable.load(Ordering::Relaxed).to_value(),
                "constructed" => self.constructed.load(Ordering::Relaxed).to_value(),
                "construct" => self.construct.load(Ordering::Relaxed).to_value(),
                "read-only" => 17_u32.to_value(),
                "caps" => gst::Caps::new_any().to_value(),
                other => panic!("unexpected read: {other}"),
            }
        }
    }
    impl GstObjectImpl for PropertyElement {}
    impl ElementImpl for PropertyElement {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(META.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "Property fixture",
                    "Generic",
                    "Real property flag fixture",
                    "CeraLive",
                )
            }))
        }
    }
}

glib::wrapper! {
    pub struct PropertyElement(ObjectSubclass<imp::PropertyElement>)
        @extends gst::Element, gst::Object;
}

fn element() -> gst::Element {
    gst::init().expect("GStreamer init");
    glib::Object::builder::<PropertyElement>()
        .property("name", "property-test")
        .property("constructed", 23_u32)
        .build()
        .upcast()
}

#[test]
fn writable_property_changes_its_observable_value() {
    // Given a real element with a writable uint property,
    let element = element();
    assert_eq!(element.property::<u32>("writable"), 0);
    // When the production spec application writes it,
    apply_properties(
        &element,
        &ElementSpec::new("property-test").prop("writable", "42"),
    )
    .expect("writable property");
    // Then the GObject getter observes the change.
    assert_eq!(element.property::<u32>("writable"), 42);
}

fn assert_refused(property: &str, expected: PropertyRejection, reason: &str) {
    // Given distinct initial values, including a value supplied during construction,
    let element = element();
    let before = (
        element.property::<u32>("writable"),
        element.property::<u32>("constructed"),
        element.property::<u32>("read-only"),
    );
    // When a post-construction spec attempts a forbidden write,
    let error = apply_properties(
        &element,
        &ElementSpec::new("property-test").prop(property, "99"),
    )
    .expect_err("a typed rejection, never a panic");
    // Then the error names the element, property and reason, and nothing changed.
    assert!(
        matches!(&error, GraphError::Property { factory, property: rejected, rejection }
        if factory == "property-test" && rejected == property && *rejection == expected)
    );
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(
        before,
        (
            element.property::<u32>("writable"),
            element.property::<u32>("constructed"),
            element.property::<u32>("read-only")
        )
    );
    assert_eq!(element.current_state(), gst::State::Null);
}

#[test]
fn construct_only_property_is_refused_without_panicking() {
    assert_refused(
        "constructed",
        PropertyRejection::ConstructOnly,
        "construct-only",
    );
}

#[test]
fn read_only_property_is_refused_without_panicking() {
    assert_refused("read-only", PropertyRejection::ReadOnly, "not writable");
}

#[test]
fn caps_special_case_also_refuses_read_only_properties() {
    // Given an element whose caps property is read-only,
    let element = element();
    // When the dedicated caps path attempts to write it,
    let error = apply_properties(
        &element,
        &ElementSpec::new("property-test").prop("caps", "video/x-raw"),
    )
    .expect_err("caps must not bypass the property guard");
    // Then it returns the same typed refusal and preserves the caps.
    assert!(
        matches!(&error, GraphError::Property { factory, property, .. }
        if factory == "property-test" && property == "caps")
    );
    assert!(error.to_string().contains("not writable"));
    assert!(element.property::<gst::Caps>("caps").is_any());
}

#[test]
fn construct_flag_without_construct_only_remains_writable() {
    // Given a CONSTRUCT property, distinct from CONSTRUCT_ONLY,
    let element = element();
    // When it is set after construction,
    apply_properties(
        &element,
        &ElementSpec::new("property-test").prop("construct", "41"),
    )
    .unwrap();
    // Then ordinary construction defaults do not prohibit later writes.
    assert_eq!(element.property::<u32>("construct"), 41);
}

#[test]
fn runtime_typed_setter_checks_both_forbidden_flags() {
    // Given a real object used through the live-control API,
    let element = element();
    for (property, expected, value) in [
        ("constructed", PropertyRejection::ConstructOnly, 23),
        ("read-only", PropertyRejection::ReadOnly, 17),
    ] {
        // When a typed write attempts to replace the original value,
        let error = element.set_property_checked(property, 99_u32).unwrap_err();
        // Then the typed reason and object path survive, and the value does not change.
        assert!(
            matches!(error, GraphError::Property { factory, property: rejected, rejection }
            if factory.contains("property-test") && rejected == property && rejection == expected)
        );
        assert_eq!(element.property::<u32>(property), value);
    }
}

#[test]
fn runtime_string_setter_checks_both_forbidden_flags() {
    // Given a real object used through the text-based live-control API,
    let element = element();
    for (property, expected, value) in [
        ("constructed", PropertyRejection::ConstructOnly, 23),
        ("read-only", PropertyRejection::ReadOnly, 17),
    ] {
        // When a textual write attempts to replace the original value,
        let error = element
            .set_property_from_str_checked(property, "99")
            .unwrap_err();
        // Then neither deserialization nor the setter bypasses the flag check.
        assert!(
            matches!(error, GraphError::Property { factory, property: rejected, rejection }
            if factory.contains("property-test") && rejected == property && rejection == expected)
        );
        assert_eq!(element.property::<u32>(property), value);
    }
}

#[test]
fn runtime_setters_preserve_writable_values() {
    // Given the same writable GObject property on independent elements,
    let typed = element();
    let text = element();
    // When both live-control APIs apply a value,
    typed.set_property_checked("writable", 35_u32).unwrap();
    text.set_property_from_str_checked("writable", "36")
        .unwrap();
    // Then both values are actually written.
    assert_eq!(typed.property::<u32>("writable"), 35);
    assert_eq!(text.property::<u32>("writable"), 36);
}

fn registered_spec() -> ElementSpec {
    gst::init().unwrap();
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        gst::Element::register(
            None,
            "cerastream-property-fixture",
            gst::Rank::NONE,
            PropertyElement::static_type(),
        )
        .unwrap()
    });
    ElementSpec::new("cerastream-property-fixture")
}

#[test]
fn rejected_preflight_returns_typed_error_and_drops_probe() {
    // Given a factory whose property can only be set during construction,
    let spec = registered_spec().prop("constructed", "99");
    // When the real factory preflight applies that spec,
    let (result, weak) =
        cerastream_core::graph::properties::preflight_element_probe_for_test(&spec);
    // Then rejection propagates and no probe survives into the fallback build.
    assert!(matches!(
        result,
        Err(GraphError::Property {
            rejection: PropertyRejection::ConstructOnly,
            ..
        })
    ));
    assert!(weak.upgrade().is_none());
}

#[test]
fn graph_realization_refuses_read_only_properties_and_can_rebuild() {
    // Given a graph with a valid element before the refused one,
    let mut spec = cerastream_core::graph::GraphSpec::new();
    spec.push(ElementSpec::new("identity"));
    spec.push(registered_spec().prop("read-only", "99"));
    // When the real graph realization runs,
    let result = cerastream_core::graph::RealizedGraph::realize(&spec);
    // Then it returns the typed rejection and a corrected graph still builds.
    assert!(matches!(
        result,
        Err(GraphError::Property {
            rejection: PropertyRejection::ReadOnly,
            ..
        })
    ));
    spec.elements[1] = registered_spec().prop("writable", "99");
    assert!(cerastream_core::graph::RealizedGraph::realize(&spec).is_ok());
}
