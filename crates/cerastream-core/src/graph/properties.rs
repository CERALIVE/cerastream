//! Checked property application — the fallible replacement for
//! `set_property_from_str`.
//!
//! `gst::Object::set_property_from_str` is a trap on any property a spec did not
//! author itself: an unknown name PANICS, and so does a value that fails to
//! deserialize into the property's type. A capability descriptor supplied by a
//! platform profile is exactly such a spec — the element it names is installed by
//! a separately-versioned plugin package, so "the property exists and takes this
//! value" is a claim about the running image, not a compile-time fact.
//!
//! [`apply_properties`] makes that claim checkable: every declared property is
//! looked up on the REAL factory's element class and its value deserialized
//! against the property's own `ParamSpec` before anything is written. A failure is
//! the typed [`GraphError::Property`], carrying the offending property name.
//!
//! [`preflight_element`] runs the same check on a throwaway probe element so a
//! caller can decide BEFORE splicing whether an element is usable. The probe is
//! never added to a pipeline and is torn down before the call returns, so a
//! rejected element cannot survive into the rebuild that follows.

use std::str::FromStr;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;

use super::error::{GraphError, PropertyRejection};
use super::spec::ElementSpec;

fn writable_property(
    object: &impl IsA<glib::Object>,
    name: &str,
) -> Result<glib::ParamSpec, PropertyRejection> {
    let pspec = object
        .find_property(name)
        .ok_or(PropertyRejection::Unknown)?;
    if pspec.flags().contains(glib::ParamFlags::CONSTRUCT_ONLY) {
        return Err(PropertyRejection::ConstructOnly);
    }
    if !pspec.flags().contains(glib::ParamFlags::WRITABLE) {
        return Err(PropertyRejection::ReadOnly);
    }
    Ok(pspec)
}

/// Fallible post-construction writes for elements and pads, including live controls.
pub trait CheckedPropertyExt: IsA<gst::Object> {
    /// Validate a write before committing associated control state.
    ///
    /// # Errors
    /// Returns the same name/flag rejection as the checked setters.
    fn check_property_writable(&self, name: &str) -> Result<(), GraphError> {
        writable_property(self.upcast_ref::<gst::Object>(), name)
            .map(|_| ())
            .map_err(|rejection| self.property_rejection(name, rejection))
    }
    /// Check existence and write flags before invoking GObject's typed setter.
    ///
    /// # Errors
    /// Returns `GraphError::Property` for unknown, read-only or construct-only properties.
    /// The caller still supplies a value of the property's declared type and range.
    fn set_property_checked(
        &self,
        name: &str,
        value: impl Into<glib::Value>,
    ) -> Result<(), GraphError> {
        self.check_property_writable(name)?;
        self.set_property(name, value);
        Ok(())
    }

    /// Deserialize against the property's ParamSpec and check post-construction writability.
    ///
    /// # Errors
    /// Returns `GraphError::Property` when the name, flags or text value are refused.
    fn set_property_from_str_checked(&self, name: &str, value: &str) -> Result<(), GraphError> {
        let reject = |rejection| self.property_rejection(name, rejection);
        let pspec = writable_property(self.upcast_ref::<gst::Object>(), name).map_err(reject)?;
        let value =
            value_from_str(&pspec, value).ok_or_else(|| reject(PropertyRejection::Unparseable))?;
        self.set_property(name, value);
        Ok(())
    }

    #[doc(hidden)]
    fn property_rejection(&self, name: &str, rejection: PropertyRejection) -> GraphError {
        GraphError::Property {
            factory: self.path_string().to_string(),
            property: name.to_string(),
            rejection,
        }
    }
}

impl<T: IsA<gst::Object>> CheckedPropertyExt for T {}

/// Deserialize `value` for `pspec` exactly the way `set_property_from_str` would,
/// including its `Structure`/`"NULL"` special case — but as an `Option` rather
/// than a panic.
fn value_from_str(pspec: &glib::ParamSpec, value: &str) -> Option<glib::Value> {
    if pspec.value_type() == gst::Structure::static_type() && value == "NULL" {
        return Some(None::<gst::Structure>.to_value());
    }
    glib::Value::deserialize_with_pspec(value, pspec).ok()
}

/// Apply every declared property of `spec` onto `element`, verifying each exists
/// on the element class and parses into its type first.
///
/// `caps` keeps its dedicated path (`gst::Caps::from_str` → typed
/// [`GraphError::Caps`]) because a capsfilter's caps string is not a plain
/// property value.
///
/// # Errors
/// [`GraphError::Property`] naming the first property the element refused;
/// [`GraphError::Caps`] for an unparseable caps string.
pub fn apply_properties(element: &gst::Element, spec: &ElementSpec) -> Result<(), GraphError> {
    for (key, value) in &spec.props {
        let reject = |rejection| GraphError::Property {
            factory: spec.factory.clone(),
            property: key.clone(),
            rejection,
        };
        let pspec = writable_property(element, key).map_err(reject)?;
        if key == "caps" {
            let caps = gst::Caps::from_str(value).map_err(|source| GraphError::Caps {
                caps: value.clone(),
                source,
            })?;
            element.set_property("caps", &caps);
            continue;
        }
        let value =
            value_from_str(&pspec, value).ok_or_else(|| reject(PropertyRejection::Unparseable))?;
        element.set_property(key, value);
    }
    Ok(())
}

/// Verify `spec`'s factory is installed and accepts every property `spec`
/// declares, WITHOUT adding anything to a pipeline.
///
/// The check runs against a probe element built from the real factory — property
/// existence and value parsing are class-level facts, so the probe answers for
/// the element the graph would build. The probe is returned to `Null` and dropped
/// before this returns, which is what lets a caller fall back to a different
/// element without a half-configured one lingering.
///
/// # Errors
/// [`GraphError::MissingElement`] when the factory is not installed,
/// [`GraphError::ElementBuild`] when it cannot be instantiated,
/// [`GraphError::ElementPreflight`] when its NULL→READY trial fails, and
/// [`GraphError::Property`]/[`GraphError::Caps`] from [`apply_properties`].
pub fn preflight_element(spec: &ElementSpec) -> Result<(), GraphError> {
    preflight_probe(spec).0
}

/// [`preflight_element`] plus a weak handle to the probe it built.
///
/// Test-only seam: a caller asserts `upgrade().is_none()` to prove the probe was
/// torn down rather than merely dropped out of sight. Exposed as
/// `#[doc(hidden)] pub` (not `#[cfg(test)]`) so integration tests — separate
/// crates from this lib — can reach it. Not a supported public API.
#[doc(hidden)]
pub fn preflight_element_probe_for_test(
    spec: &ElementSpec,
) -> (Result<(), GraphError>, glib::WeakRef<gst::Element>) {
    preflight_probe(spec)
}

fn preflight_probe(spec: &ElementSpec) -> (Result<(), GraphError>, glib::WeakRef<gst::Element>) {
    let weak = glib::WeakRef::new();
    if gst::ElementFactory::find(&spec.factory).is_none() {
        return (Err(GraphError::MissingElement(spec.factory.clone())), weak);
    }
    let probe = match gst::ElementFactory::make(&spec.factory).build() {
        Ok(probe) => probe,
        Err(source) => {
            let err = GraphError::ElementBuild {
                factory: spec.factory.clone(),
                source,
            };
            return (Err(err), weak);
        }
    };
    weak.set(Some(&probe));
    let result = apply_properties(&probe, spec).and_then(|()| {
        probe
            .set_state(gst::State::Ready)
            .map(|_| ())
            .map_err(|_| GraphError::ElementPreflight {
                factory: spec.factory.clone(),
            })
    });
    // The probe never joined a pipeline, so nothing else holds a reference: the
    // explicit Null plus this drop is the whole teardown.
    let _ = probe.set_state(gst::State::Null);
    drop(probe);
    (result, weak)
}

/// Tear down the elements a failed [`super::realize::RealizedGraph::realize`]
/// already added: back to `Null`, then out of the pipeline. Without this the
/// pipeline would be dropped holding elements that were never stopped, and a
/// rebuild would race their teardown.
pub(super) fn teardown_partial(pipeline: &gst::Pipeline, elements: &[gst::Element]) {
    let _ = pipeline.set_state(gst::State::Null);
    for element in elements {
        let _ = element.set_state(gst::State::Null);
        let _ = pipeline.remove(element);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init() {
        gst::init().expect("gst init");
    }

    /// A property the element class does not expose is the typed rejection —
    /// not the silent no-op a raw `g_object_set` would give, and not a panic.
    #[test]
    fn an_unknown_property_is_typed_not_a_panic() {
        init();
        // `rc-mode` is real on RK3588's `mpph264enc` and absent on `x264enc`:
        // exactly the shape of a descriptor pointed at the wrong element.
        let spec = ElementSpec::new("x264enc").prop("rc-mode", "cbr");
        match preflight_element(&spec) {
            Err(GraphError::Property {
                factory,
                property,
                rejection,
            }) => {
                assert_eq!(factory, "x264enc");
                assert_eq!(property, "rc-mode");
                assert_eq!(rejection, PropertyRejection::Unknown);
            }
            other => panic!("expected a typed property rejection, got {other:?}"),
        }
    }

    /// A real property with a value that cannot be deserialized into its type is
    /// the other half of the same rejection — `set_property_from_str` panics here.
    #[test]
    fn an_unparseable_value_is_typed_not_a_panic() {
        init();
        let spec = ElementSpec::new("x264enc").prop("speed-preset", "not-a-preset");
        match preflight_element(&spec) {
            Err(GraphError::Property {
                property,
                rejection,
                ..
            }) => {
                assert_eq!(property, "speed-preset");
                assert_eq!(rejection, PropertyRejection::Unparseable);
            }
            other => panic!("expected a typed property rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_satisfiable_spec_passes_preflight() {
        init();
        let spec = ElementSpec::new("x264enc")
            .prop("speed-preset", "ultrafast")
            .prop("tune", "zerolatency")
            .prop("bitrate", "1500");
        assert!(preflight_element(&spec).is_ok());
    }

    #[test]
    fn a_missing_factory_is_reported_before_any_property_is_read() {
        init();
        let spec = ElementSpec::new("no-such-factory-xyz").prop("whatever", "1");
        assert!(matches!(
            preflight_element(&spec),
            Err(GraphError::MissingElement(f)) if f == "no-such-factory-xyz"
        ));
    }

    #[test]
    fn a_ready_state_failure_is_a_typed_preflight_rejection() {
        // Given a source whose backing file cannot be opened,
        init();
        let spec =
            ElementSpec::new("filesink").prop("location", "/proc/1/cerastream-ready-preflight");

        // When its element preflight performs the READY-state trial,
        let result = preflight_element(&spec);

        // Then activation failure is typed instead of passing a class-only check.
        assert!(matches!(
            result,
            Err(GraphError::ElementPreflight { factory }) if factory == "filesink"
        ));
    }

    /// The teardown claim, proven rather than asserted in prose: after a rejected
    /// preflight the probe element is gone, so the caller's fallback rebuild
    /// cannot inherit a half-configured element.
    #[test]
    fn a_rejected_probe_is_torn_down_before_the_rebuild() {
        init();
        let spec = ElementSpec::new("x264enc").prop("rc-mode", "cbr");
        let (result, probe) = preflight_element_probe_for_test(&spec);
        assert!(result.is_err(), "the probe must have been rejected");
        assert!(
            probe.upgrade().is_none(),
            "the probe element outlived its preflight"
        );
    }

    /// The happy path tears the probe down too — the check is a check, never a
    /// way to smuggle a pre-built element out.
    #[test]
    fn an_accepted_probe_is_torn_down_too() {
        init();
        let spec = ElementSpec::new("x264enc").prop("bitrate", "1500");
        let (result, probe) = preflight_element_probe_for_test(&spec);
        assert!(result.is_ok());
        assert!(probe.upgrade().is_none());
    }

    /// The other half of the teardown contract: the elements a failed realize
    /// ALREADY added come back out, stopped, so the pipeline it drops is empty
    /// and a rebuild starts from nothing.
    #[test]
    fn teardown_empties_the_pipeline_it_was_given() {
        init();
        let pipeline = gst::Pipeline::new();
        let elements: Vec<gst::Element> = (0..3)
            .map(|_| {
                gst::ElementFactory::make("identity")
                    .build()
                    .expect("build")
            })
            .collect();
        for element in &elements {
            pipeline.add(element).expect("add");
        }
        assert_eq!(pipeline.children().len(), 3);

        teardown_partial(&pipeline, &elements);

        assert!(
            pipeline.children().is_empty(),
            "a failed realize must not drop a pipeline that still owns elements"
        );
        for element in &elements {
            assert!(element.parent().is_none(), "element still has a parent");
            assert_eq!(element.current_state(), gst::State::Null);
        }
    }
}
