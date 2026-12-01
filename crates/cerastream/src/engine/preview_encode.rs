//! Live-preview encoder selection: the ONE site that turns a platform's HAL
//! preview capability plus the operator's `preview_encode` setting into the
//! concrete [`PreviewEncode`] the session graph is built with.
//!
//! It lives in the binary, not in `cerastream-core`, because it is the only
//! layer allowed to know both halves: `cerastream-core` has no dependency on
//! `cerastream-hal` at all (the edge points the other way), which is what makes
//! the generic preview/config/IPC modules structurally incapable of hardcoding a
//! board. `cerastream-hal/tests/preview_selection_layout.rs` guards that.
//!
//! ## The fallback taxonomy
//!
//! Four outcomes, deliberately distinguished — collapsing them would leave an
//! operator staring at "software" with no way to tell a board that cannot do
//! this from a board whose plugin package is wrong:
//!
//! | # | Situation | Result | Reported as |
//! |---|-----------|--------|-------------|
//! | a | the platform publishes no preview capability | software | nothing — the toggle is never offered, so nothing fell back |
//! | b | capability published, factory not installed | software | `factory-missing` |
//! | c | factory installed, but it refuses a declared property | software | `property-failure` + the property |
//! | d | built fine, then failed a state transition | the existing preview error path | unchanged by this module |
//!
//! (d) is deliberately absent from the code below: once the graph is built the
//! encoder is not swapped mid-session — a state-transition failure surfaces
//! through the preview leg's own error path, exactly as a software preview
//! failure always has.
//!
//! The selection is read ONCE, when the session graph is built
//! (`engine::build`), and the resulting element is fixed for the life of that
//! session. Changing the setting therefore takes effect on the NEXT session.

use cerastream_core::config::PreviewEncodeMode as ConfigPreviewEncodeMode;
use cerastream_core::graph::{preflight_element, ElementSpec, GraphError};
use cerastream_core::preview::{
    PreviewEncode, PreviewLegSpec, PREVIEW_BITRATE_BPS, PREVIEW_HEIGHT, PREVIEW_WIDTH,
};
use cerastream_hal::{
    preview_encoder_for, HardwareKind, KeyframeIntervalUnit, PreviewDimensionSource,
    PreviewEncoderSpec,
};
use cerastream_ipc::events::PreviewEncoderRealized;
use cerastream_ipc::messages::{PreviewAvailability, PreviewEncodeFallback, PreviewEncodeMode};

use super::Engine;

/// What a session resolved its preview encoder to, and why.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreviewEncodeResolution {
    /// What the operator asked for.
    pub requested: PreviewEncodeMode,
    /// The encoder the session graph is actually built with.
    pub encode: PreviewEncode,
    /// Scaler paired with the selected preview encoder.
    pub scaler: &'static str,
    /// Set only when a `hardware` request could not be honoured.
    pub fallback: Option<PreviewEncodeFallback>,
    /// The element this platform's HAL descriptor publishes for preview, or
    /// `None` where the platform publishes none — in which case the toggle should
    /// never be offered here.
    pub selected: Option<&'static str>,
    /// Whether a preview branch was actually spliced into this session's graph.
    /// `false` (no preview server bound) means there is no realized preview
    /// encoder to report at all, which is a different statement from "software".
    pub spliced: bool,
}

impl Default for PreviewEncodeResolution {
    /// The inert resolution: software, nothing requested, no capability claimed.
    fn default() -> Self {
        Self::software(PreviewEncodeMode::Software, None)
    }
}

impl PreviewEncodeResolution {
    /// Whether the session is genuinely encoding preview in hardware.
    pub(crate) fn is_hardware(&self) -> bool {
        matches!(self.encode, PreviewEncode::Hardware { .. })
    }

    /// Record whether the session graph actually got a preview branch. Consumed
    /// at build time, where the preview publisher (and therefore the splice) is
    /// known.
    pub(crate) fn attached(mut self, spliced: bool) -> Self {
        self.spliced = spliced;
        self
    }

    /// The live-status report for this session's preview branch, or `None` when
    /// no branch was spliced — a session without a preview graph has no realized
    /// preview encoder, and saying "software" there would be an invention.
    pub(crate) fn realized(&self) -> Option<PreviewEncoderRealized> {
        self.spliced.then(|| PreviewEncoderRealized {
            selected_element: self.selected.map(str::to_string),
            realized_element: self.encode.factory().to_string(),
            mode: if self.is_hardware() {
                PreviewEncodeMode::Hardware
            } else {
                PreviewEncodeMode::Software
            },
            fallback_reason: self.fallback.clone(),
        })
    }

    /// The encoder is the ONLY preview-leg parameter this resolution decides.
    pub(crate) fn leg_spec(&self, platform: HardwareKind) -> PreviewLegSpec {
        PreviewLegSpec {
            encode: self.encode.clone(),
            scaler: self.scaler,
            program_input_is_encoder_native: cerastream_hal::profile(platform)
                .capture_normalization()
                .feeds_encoder_natively(),
            ..PreviewLegSpec::default()
        }
    }

    /// Say once, at build time, which encoder the preview branch got. A silent
    /// fallback is the failure mode this whole taxonomy exists to prevent, so a
    /// board that quietly lost hardware preview must still be diagnosable from
    /// the engine log alone — before any of it reaches an operator's screen.
    pub(crate) fn report(&self) {
        if !self.spliced {
            return;
        }
        match &self.fallback {
            Some(reason) => cerastream_core::jlog!(
                Info,
                "preview: hardware encode requested but unavailable ({reason:?}); \
                 the preview branch is encoding in software"
            ),
            None if self.is_hardware() => {
                cerastream_core::jlog!(Info, "preview: the preview branch is encoding in hardware");
            }
            None => {}
        }
    }

    fn software(requested: PreviewEncodeMode, selected: Option<&'static str>) -> Self {
        Self {
            requested,
            encode: PreviewEncode::default(),
            scaler: "videoscale",
            fallback: None,
            selected,
            spliced: false,
        }
    }

    fn fell_back(
        requested: PreviewEncodeMode,
        selected: &'static str,
        fallback: PreviewEncodeFallback,
    ) -> Self {
        Self {
            requested,
            encode: PreviewEncode::default(),
            scaler: "videoscale",
            fallback: Some(fallback),
            selected: Some(selected),
            spliced: false,
        }
    }
}

/// Resolve the preview encoder for a platform + requested mode.
///
/// `capability` is the platform's published descriptor
/// ([`preview_encoder_for`]); passing it in rather than looking it up keeps the
/// taxonomy testable against a synthetic descriptor on any host.
pub(crate) fn resolve_preview_encode(
    capability: Option<PreviewEncoderSpec>,
    requested: PreviewEncodeMode,
    key_int_max: u32,
) -> PreviewEncodeResolution {
    // (a) No capability: software, and NOT a fallback — there was never an offer
    // to fall back from.
    let Some(spec) = capability else {
        return PreviewEncodeResolution::software(requested, None);
    };
    if requested == PreviewEncodeMode::Software {
        return PreviewEncodeResolution::software(requested, Some(spec.element));
    }

    let element = hardware_element_spec(&spec, key_int_max);
    // (b) + (c) are both answered by one real preflight against the installed
    // factory: it reports a missing factory and a refused property separately,
    // and tears its probe down either way, so nothing half-built survives into
    // the software rebuild below.
    match preflight_element(&element) {
        Ok(()) => PreviewEncodeResolution {
            requested,
            encode: PreviewEncode::Hardware {
                factory: spec.element.to_string(),
                properties: element.props,
            },
            scaler: spec.scaler,
            fallback: None,
            selected: Some(spec.element),
            spliced: false,
        },
        Err(GraphError::MissingElement(_)) => PreviewEncodeResolution::fell_back(
            requested,
            spec.element,
            PreviewEncodeFallback::FactoryMissing,
        ),
        Err(GraphError::Property { property, .. }) => PreviewEncodeResolution::fell_back(
            requested,
            spec.element,
            PreviewEncodeFallback::PropertyFailure { property },
        ),
        // Any other realize-time failure is still a hardware encoder we cannot
        // configure; report it as the property-failure it functionally is rather
        // than build an element we know is wrong.
        Err(_) => PreviewEncodeResolution::fell_back(
            requested,
            spec.element,
            PreviewEncodeFallback::PropertyFailure {
                property: spec.bitrate.property.to_string(),
            },
        ),
    }
}

#[cfg(test)]
#[path = "tests/preview_scaler.rs"]
mod scaler_tests;

/// Flatten a platform's preview descriptor into the element spec the preview
/// branch should build: its static properties, its keyframe cadence, and its
/// bitrate — each spelled the way THAT element spells it.
///
/// This is the whole reason the descriptor is complete rather than a factory
/// name. A bare element inherits the plugin package's own defaults for rate
/// control, which the image pipeline bumps independently of this engine.
fn hardware_element_spec(spec: &PreviewEncoderSpec, key_int_max: u32) -> ElementSpec {
    let mut element = ElementSpec::new(spec.element);
    for (key, value) in spec.static_properties {
        element = element.prop(key, *value);
    }
    element = element.prop(
        spec.keyframe.interval_property,
        keyframe_value(spec, key_int_max).to_string(),
    );
    element = element.prop(
        spec.bitrate.property,
        spec.bitrate.value_for(PREVIEW_BITRATE_BPS).to_string(),
    );
    if let PreviewDimensionSource::EncoderProperties {
        width_property,
        height_property,
    } = spec.caps.dimensions
    {
        element = element
            .prop(width_property, PREVIEW_WIDTH.to_string())
            .prop(height_property, PREVIEW_HEIGHT.to_string());
    }
    element
}

/// The keyframe interval in the unit the element's property expects. The preview
/// cadence is authored in frames; a millisecond-based property is converted at
/// the preview branch's nominal 30 fps.
fn keyframe_value(spec: &PreviewEncoderSpec, key_int_max: u32) -> u32 {
    match spec.keyframe.interval_unit {
        KeyframeIntervalUnit::Frames => key_int_max,
        KeyframeIntervalUnit::Milliseconds => key_int_max * 1000 / PREVIEW_NOMINAL_FPS,
    }
}

const PREVIEW_NOMINAL_FPS: u32 = 30;

/// The platform's published preview capability, or `None` where there is none.
pub(crate) fn preview_capability(platform: HardwareKind) -> Option<PreviewEncoderSpec> {
    preview_encoder_for(platform)
}

impl Engine {
    /// Resolve the saved preference without the live graph's splice policy.
    pub(crate) fn preview_encode_resolution(&self) -> PreviewEncodeResolution {
        self.resolve_preview_preference(false)
    }

    /// A sealed live graph may try hardware preview, but must not splice the
    /// resolver's software result if hardware is unavailable.
    pub(super) fn resolve_preview_preference(
        &self,
        hardware_only: bool,
    ) -> PreviewEncodeResolution {
        let requested = wire_mode_from_config(self.cfg.lock().preview.preview_encode);
        let effective = if hardware_only {
            PreviewEncodeMode::Hardware
        } else {
            requested
        };
        #[cfg(test)]
        let capability = (*self.preview_capability_override.lock())
            .or_else(|| preview_capability(self.platform));
        #[cfg(not(test))]
        let capability = preview_capability(self.platform);
        let mut resolution =
            resolve_preview_encode(capability, effective, PreviewLegSpec::default().key_int_max);
        resolution.requested = requested;
        resolution
    }

    /// The preview block `get-capabilities` reports: `run.rs`'s bind outcome,
    /// stamped with this PLATFORM's hardware-preview capability.
    ///
    /// The capability rides the capability fetch — which a consumer performs
    /// while IDLE — rather than stream status, because that is when an operator
    /// decides whether to ask for hardware preview at all. It is answered from
    /// the HAL descriptor directly, so it is true of the board regardless of what
    /// any session resolved.
    pub(crate) fn preview_capability_report(&self) -> Option<PreviewAvailability> {
        let mut availability = self.preview_availability.get().cloned()?;
        availability.preview_hw_capability = Some(preview_capability(self.platform).is_some());
        Some(availability)
    }
}

/// Map the wire vocabulary onto the config vocabulary. The two enums are
/// deliberately separate types (`cerastream-ipc` does not depend on
/// `cerastream-core`); this function is the single crossing point, and
/// `the_wire_and_config_vocabularies_stay_in_lockstep` pins it.
pub(crate) fn config_mode_from_wire(mode: PreviewEncodeMode) -> ConfigPreviewEncodeMode {
    match mode {
        PreviewEncodeMode::Software => ConfigPreviewEncodeMode::Software,
        PreviewEncodeMode::Hardware => ConfigPreviewEncodeMode::Hardware,
    }
}

/// The config vocabulary as it reaches the wire.
pub(crate) fn wire_mode_from_config(mode: ConfigPreviewEncodeMode) -> PreviewEncodeMode {
    match mode {
        ConfigPreviewEncodeMode::Software => PreviewEncodeMode::Software,
        ConfigPreviewEncodeMode::Hardware => PreviewEncodeMode::Hardware,
    }
}
