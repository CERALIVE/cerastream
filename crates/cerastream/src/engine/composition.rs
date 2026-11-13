//! RK3588 two-leg composition policy and live-control seam.

use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::Arc;
use std::time::Instant;

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::properties::preflight_element;
use cerastream_core::graph::{ElementSpec, Framerate, Overrides, Resolution};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_hal::platform::Slot;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::messages::CompositionConfig;

#[cfg(test)]
use super::capture::source_mode::resolve_source_mode;
use super::capture::CaptureLegTarget;
use super::capture_rebind::CaptureRebindCtx;
use super::platform_plan::PlatformPlan;
use super::{Engine, Leg, SwitchMetrics};
use cerastream_core::switching::SwitchEngine;

mod build;
pub(crate) mod geometry;
mod live;
mod readiness;
#[cfg(test)]
pub(crate) use live::apply_live_change_with;
pub(crate) use live::CompositionProperty;
pub(super) use readiness::probe as readiness;
pub(crate) use readiness::CompositionReadiness;

pub(super) const COMPOSITOR_FACTORY: &str = "rgacompositor";
pub(super) const PRIMARY_PAD_INDEX: u32 = 0;
pub(super) const SECONDARY_PAD_INDEX: u32 = 1;

/// The accumulator format, shared by the PRIMARY leg's pad caps and the pinned
/// program output so the two cannot drift apart.
pub(super) const COMPOSITOR_PIXEL_FORMAT: &str = "NV12";
pub(super) const SECONDARY_PIXEL_FORMAT: &str = "BGRA";

#[derive(Debug, Clone)]
pub(super) struct CompositionSelection {
    pub(super) primary: DiscoveredDevice,
    pub(super) secondary: DiscoveredDevice,
}

pub(super) struct CompositionSession {
    pub(super) element: gst::Element,
    pub(super) primary_input_id: String,
    pub(super) secondary_input_id: String,
    /// `Some(since)` when `rgacompositor` refuses a frame or its PRIMARY leg
    /// fails; `None` while healthy.
    ///
    /// `gst_aggregator_aggregate_func` answers an `aggregate()` error by calling
    /// `gst_aggregator_pad_set_flushing` on EVERY sink pad
    /// (gstaggregator.c:1540-1551), so each surviving leg then posts its own
    /// `Internal data stream error`. The latch is what tells those consequences
    /// apart from independent leg failures. The timestamp exists for
    /// `composition_suspend`'s grace timer: a primary loss that is not
    /// rejoined within `COMPOSITION_SUSPEND_GRACE_MS` triggers an internal
    /// transition to a secondary-only stream (see `engine/composition_suspend.rs`).
    down_since: Option<Instant>,
    config: CompositionConfig,
    #[cfg(test)]
    property_writes: Option<Arc<Mutex<Vec<CompositionProperty>>>>,
}

pub(super) struct CompositionInputs {
    pub(super) session: CompositionSession,
    pub(super) legs: Vec<Leg>,
    pub(super) capture_targets: BTreeMap<String, CaptureLegTarget>,
    pub(super) degraded_inputs: Vec<String>,
    pub(super) rebind: CaptureRebindCtx,
    pub(super) active: String,
    pub(super) input_codec: Option<String>,
    pub(super) switch_engine: SwitchEngine,
    pub(super) metrics: std::sync::Arc<Mutex<SwitchMetrics>>,
}

impl CompositionSession {
    pub(super) fn new(
        element: gst::Element,
        primary_input_id: String,
        config: CompositionConfig,
    ) -> Self {
        Self {
            element,
            primary_input_id,
            secondary_input_id: config.secondary_input_id.clone(),
            down_since: None,
            config,
            #[cfg(test)]
            property_writes: None,
        }
    }

    pub(super) const fn is_down(&self) -> bool {
        self.down_since.is_some()
    }

    pub(super) fn mark_down(&mut self) {
        self.down_since = Some(Instant::now());
    }

    pub(super) const fn mark_up(&mut self) {
        self.down_since = None;
    }

    /// When the primary/compositor was marked down, for `composition_suspend`'s
    /// grace timer. `None` while up.
    pub(super) const fn down_since(&self) -> Option<Instant> {
        self.down_since
    }

    /// Test-only seam so a grace-period test can backdate the down latch
    /// instead of sleeping real wall-clock time.
    #[cfg(test)]
    pub(super) fn mark_down_since(&mut self, since: Instant) {
        self.down_since = Some(since);
    }

    #[cfg(test)]
    pub(super) fn fake(
        element: gst::Element,
        primary_input_id: String,
        config: CompositionConfig,
        property_writes: Arc<Mutex<Vec<CompositionProperty>>>,
    ) -> Self {
        Self {
            element,
            primary_input_id,
            secondary_input_id: config.secondary_input_id.clone(),
            down_since: None,
            config,
            property_writes: Some(property_writes),
        }
    }

    pub(super) fn config(&self) -> &CompositionConfig {
        &self.config
    }

    pub(super) fn commit(&mut self, config: CompositionConfig) {
        self.secondary_input_id = config.secondary_input_id.clone();
        self.config = config;
    }

    pub(super) fn check_properties_writable(&self) -> Result<(), EngineError> {
        #[cfg(test)]
        if self.property_writes.is_some() {
            return Ok(());
        }
        self.element
            .check_property_writable("layout")
            .map_err(super::encode::property_error)?;
        if let Some(pad) = self.element.static_pad("sink_1") {
            pad.check_property_writable("alpha")
                .map_err(super::encode::property_error)?;
        }
        for name in ["sink_0", "sink_1"] {
            if let Some(pad) = self.element.static_pad(name) {
                for property in ["xpos", "ypos", "width", "height"] {
                    pad.check_property_writable(property)
                        .map_err(super::encode::property_error)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn write_property(&self, property: CompositionProperty) -> Result<(), EngineError> {
        #[cfg(test)]
        if let Some(writes) = &self.property_writes {
            writes.lock().push(property);
            return Ok(());
        }
        match property {
            CompositionProperty::Layout(layout) => self
                .element
                .set_property_from_str_checked("layout", layout.as_str())
                .map_err(super::encode::property_error)?,
            CompositionProperty::Alpha(alpha) => {
                if let Some(pad) = self.element.static_pad("sink_1") {
                    pad.set_property_checked("alpha", alpha)
                        .map_err(super::encode::property_error)?;
                }
            }
            CompositionProperty::Rect {
                pad,
                xpos,
                ypos,
                width,
                height,
            } => {
                if let Some(pad) = self.element.static_pad(&format!("sink_{pad}")) {
                    for (name, value) in [
                        ("xpos", xpos),
                        ("ypos", ypos),
                        ("width", width),
                        ("height", height),
                    ] {
                        if let Some(value) = value {
                            pad.set_property_checked(name, value)
                                .map_err(super::encode::property_error)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn composition_caps(overrides: &Overrides, format: &str) -> String {
    let (width, height) = overrides.resolution.map_or((640, 480), Resolution::dims);
    let framerate = overrides.framerate.map_or("30/1", Framerate::fraction);
    format!(
        "video/x-raw(memory:DMABuf),format={format},width={width},height={height},framerate={framerate},interlace-mode=progressive"
    )
}

#[cfg(test)]
pub(super) fn secondary_source_framerate(
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> Option<Framerate> {
    let session = overrides.framerate?;
    let Some(media_type) = super::devices::capture_family_from_caps(&device.caps_summary)
        .map(super::devices::family_media_type)
    else {
        return Some(session);
    };
    Some(resolve_source_mode(device, media_type, overrides).framerate)
}

pub(super) fn available(plan: PlatformPlan) -> bool {
    available_with(plan, |spec| {
        gst::init().is_ok() && preflight_element(spec).is_ok()
    })
}

pub(crate) fn available_with(
    plan: PlatformPlan,
    ready_trial: impl FnOnce(&ElementSpec) -> bool,
) -> bool {
    plan.provider(Slot::Compose).is_ok() && ready_trial(&ElementSpec::new(COMPOSITOR_FACTORY))
}

pub(super) fn validate_request(
    plan: PlatformPlan,
    primary_input_id: Option<&str>,
    config: &CompositionConfig,
    devices: &[DiscoveredDevice],
) -> Result<CompositionSelection, EngineError> {
    validate_request_with(plan, primary_input_id, config, devices, available(plan))
}

impl Engine {
    pub(super) fn resolve_composition(
        &self,
        primary_input_id: Option<&str>,
        config: Option<&CompositionConfig>,
    ) -> Result<Option<CompositionSelection>, EngineError> {
        let Some(config) = config else {
            return Ok(None);
        };
        let devices = super::devices::capture_video_devices(&self.device_registry_guard());
        validate_request(self.plan, primary_input_id, config, &devices).map(Some)
    }
}

pub(super) fn composition_capture_unavailable(device: &str, cause: CaptureCause) -> EngineError {
    EngineError::CaptureUnavailable {
        message: format!(
            "capture-source-unavailable: composition primary '{device}' did not reach PLAYING"
        ),
        capture_causes: vec![CaptureCauseEntry {
            device: device.to_string(),
            cause,
        }],
    }
}

pub(super) fn secondary_capture_unavailable(device: &str, cause: CaptureCause) -> EngineError {
    EngineError::CaptureUnavailable {
        message: format!(
            "capture-source-unavailable: composition secondary '{device}' did not reach PLAYING"
        ),
        capture_causes: vec![CaptureCauseEntry {
            device: device.to_string(),
            cause,
        }],
    }
}

pub(super) fn validate_geometry_support(config: &CompositionConfig) -> Result<(), EngineError> {
    geometry::validate(config)
}

pub(crate) fn validate_request_with(
    plan: PlatformPlan,
    primary_input_id: Option<&str>,
    config: &CompositionConfig,
    devices: &[DiscoveredDevice],
    ready: bool,
) -> Result<CompositionSelection, EngineError> {
    validate_geometry_support(config)?;
    if plan.provider(Slot::Compose).is_err() || !ready {
        return Err(capture_refusal(
            "composition-unsupported: rgacompositor did not pass its READY backend trial",
            "composition",
            CaptureCause::CompositionUnsupported,
        ));
    }
    if config.secondary_input_id.trim().is_empty() {
        return Err(secondary_unavailable(&config.secondary_input_id));
    }
    if config
        .alpha
        .is_some_and(|alpha| !alpha.is_finite() || !(0.0..=1.0).contains(&alpha))
    {
        return Err(EngineError::ParamsInvalid(
            "composition alpha must be finite and between 0 and 1".to_string(),
        ));
    }
    let secondary = devices
        .iter()
        .find(|device| device.id == config.secondary_input_id)
        .cloned()
        .ok_or_else(|| secondary_unavailable(&config.secondary_input_id))?;
    let primary = match primary_input_id {
        Some(id) if id == config.secondary_input_id => {
            return Err(secondary_unavailable(&config.secondary_input_id));
        }
        Some(id) => devices
            .iter()
            .find(|device| device.id == id)
            .cloned()
            .ok_or_else(|| EngineError::DeviceNotFound(id.to_string()))?,
        None => devices
            .iter()
            .find(|device| device.id != config.secondary_input_id)
            .cloned()
            .ok_or_else(|| secondary_unavailable(&config.secondary_input_id))?,
    };
    Ok(CompositionSelection { primary, secondary })
}

impl super::Session {
    /// Composition sessions' own `capture` block: `capture_state.rs`'s
    /// `Session::capture_status` explicitly excludes composition sessions
    /// (see its doc comment), and this is composition's: `Degraded` while the
    /// primary/compositor is down or a secondary leg is degraded, `Normal`
    /// otherwise. Composition never reports `CaptureState::Standby` here — a
    /// session with BOTH cameras lost has already been rebuilt into an
    /// ordinary (non-composition) session by `composition_suspend`'s Suspend
    /// transition by the time that would apply, so this function's caller
    /// sees `composition: None` and falls through to the ordinary
    /// `capture_status` instead.
    pub(super) fn composition_capture_status(
        &self,
    ) -> Option<cerastream_ipc::events::CaptureStatus> {
        use cerastream_ipc::events::{CaptureState, CaptureStatus, DegradedInput};
        let composition = self.composition.as_ref()?;
        let state = if composition.is_down() || !self.degraded_inputs.is_empty() {
            CaptureState::Degraded
        } else {
            CaptureState::Normal
        };
        let live_inputs = self
            .legs
            .iter()
            .filter(|leg| leg.is_capture)
            .map(|leg| leg.id.clone())
            .collect();
        let degraded_inputs = self
            .degraded_inputs
            .iter()
            .map(|id| DegradedInput {
                input_id: id.clone(),
                cause: None,
            })
            .collect();
        Some(CaptureStatus {
            state,
            live_inputs,
            degraded_inputs,
            standby_since_ms: None,
            suspension: None,
            transition: None,
            active_source: None,
            retime: None,
            failover_rate_policy: self.failover_rate_policy,
        })
    }
}

pub(super) fn secondary_unavailable(input_id: &str) -> EngineError {
    capture_refusal(
        &format!("secondary-unavailable: capture input '{input_id}' is not available"),
        input_id,
        CaptureCause::SecondaryUnavailable,
    )
}

fn capture_refusal(message: &str, device: &str, cause: CaptureCause) -> EngineError {
    EngineError::CaptureUnavailable {
        message: message.to_string(),
        capture_causes: vec![CaptureCauseEntry {
            device: device.to_string(),
            cause,
        }],
    }
}
