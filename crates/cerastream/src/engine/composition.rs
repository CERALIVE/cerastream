//! RK3588 two-leg composition policy and live-control seam.

use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::Arc;

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::properties::preflight_element;
use cerastream_core::graph::{ElementSpec, Framerate, Overrides, Resolution};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::messages::CompositionConfig;

use super::capture::CaptureLegTarget;
use super::capture_rebind::CaptureRebindCtx;
use super::{Engine, Leg, SwitchMetrics};
use cerastream_core::switching::SwitchEngine;

mod build;
mod live;
#[cfg(test)]
pub(crate) use live::apply_live_change_with;
pub(crate) use live::CompositionProperty;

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
    /// Latched when `rgacompositor` refuses a frame or its PRIMARY leg fails.
    ///
    /// `gst_aggregator_aggregate_func` answers an `aggregate()` error by calling
    /// `gst_aggregator_pad_set_flushing` on EVERY sink pad
    /// (gstaggregator.c:1540-1551), so each surviving leg then posts its own
    /// `Internal data stream error`. The latch is what tells those consequences
    /// apart from independent leg failures.
    down: bool,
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
            down: false,
            config,
            #[cfg(test)]
            property_writes: None,
        }
    }

    pub(super) const fn is_down(&self) -> bool {
        self.down
    }

    pub(super) const fn mark_down(&mut self) {
        self.down = true;
    }

    pub(super) const fn mark_up(&mut self) {
        self.down = false;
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
            down: false,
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
        }
        Ok(())
    }
}

pub(super) const SECONDARY_FRAMERATE_RANGE: &str = "(fraction)[1/1,120/1]";

/// The PRIMARY leg's caps, and — byte-identically — the pinned compositor output.
///
/// The framerate is the session's exact configured rate: the primary drives the
/// composition's canonical output timeline, and the pin on `rgacompositor`'s src
/// pad is what stops `GstVideoAggregator` fixating to its pad-template minimum
/// (see `AGENTS.md` "THE COMPOSITOR'S OUTPUT IS PINNED"). Neither may float.
pub(crate) fn composition_caps(overrides: &Overrides, format: &str) -> String {
    let (width, height) = overrides.resolution.map_or((640, 480), Resolution::dims);
    let framerate = overrides.framerate.map_or("30/1", Framerate::fraction);
    format!(
        "video/x-raw(memory:DMABuf),format={format},width={width},height={height},framerate={framerate},interlace-mode=progressive"
    )
}

/// The SECONDARY leg's caps: the session geometry, but an OPEN framerate range.
///
/// Pinning the overlay to the session's exact rate asks the secondary's own
/// capture negotiation for a rate the physical device may have no mode for at
/// any resolution — a webcam whose raw family caps at 30 fps cannot answer a
/// 59.94 fps request, so the leg fails `negotiation_failed` and the PiP never
/// opens. Board-bisected on the OPi: the secondary opens fine at 2160p×30 and
/// even upscales, and fails identically at 1080p×59.94 and 2160p×59.94, so
/// framerate — not resolution — is the sole discriminator.
///
/// Interleaving a slower overlay into the primary's timeline is
/// `GstVideoAggregator`'s own designed job, and `rgacompositor` overrides none
/// of the per-pad rate selection or aggregate-loop timing that does it.
pub(super) fn composition_secondary_caps(overrides: &Overrides) -> String {
    let (width, height) = overrides.resolution.map_or((640, 480), Resolution::dims);
    format!(
        "video/x-raw(memory:DMABuf),format={SECONDARY_PIXEL_FORMAT},width={width},height={height},framerate={SECONDARY_FRAMERATE_RANGE},interlace-mode=progressive"
    )
}

pub(super) fn available(platform: HardwareKind) -> bool {
    available_with(platform, |spec| {
        gst::init().is_ok() && preflight_element(spec).is_ok()
    })
}

pub(crate) fn available_with(
    platform: HardwareKind,
    ready_trial: impl FnOnce(&ElementSpec) -> bool,
) -> bool {
    platform == HardwareKind::Rk3588 && ready_trial(&ElementSpec::new(COMPOSITOR_FACTORY))
}

pub(super) fn validate_request(
    platform: HardwareKind,
    primary_input_id: Option<&str>,
    config: &CompositionConfig,
    devices: &[DiscoveredDevice],
) -> Result<CompositionSelection, EngineError> {
    validate_request_with(
        platform,
        primary_input_id,
        config,
        devices,
        available(platform),
    )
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
        validate_request(self.platform, primary_input_id, config, &devices).map(Some)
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

pub(crate) fn validate_request_with(
    platform: HardwareKind,
    primary_input_id: Option<&str>,
    config: &CompositionConfig,
    devices: &[DiscoveredDevice],
    ready: bool,
) -> Result<CompositionSelection, EngineError> {
    if platform != HardwareKind::Rk3588 || !ready {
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
