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
use cerastream_core::sources::{CapsEntry, DiscoveredDevice};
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

pub(crate) fn composition_caps(overrides: &Overrides, format: &str) -> String {
    let (width, height) = overrides.resolution.map_or((640, 480), Resolution::dims);
    let framerate = overrides.framerate.map_or("30/1", Framerate::fraction);
    format!(
        "video/x-raw(memory:DMABuf),format={format},width={width},height={height},framerate={framerate},interlace-mode=progressive"
    )
}

const FRAMERATES_DESCENDING: [Framerate; 6] = [
    Framerate::F60,
    Framerate::F5994,
    Framerate::F50,
    Framerate::F30,
    Framerate::F2997,
    Framerate::F25,
];

fn rate_value(fraction: &str) -> Option<f64> {
    let (num, den) = fraction.split_once('/').unwrap_or((fraction, "1"));
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    (den != 0.0).then_some(num / den)
}

/// The rate the composition SECONDARY's own capture is asked to produce.
///
/// The secondary is an overlay: `videorate` sits between its capture and
/// `rgacompositor`'s sink pad, so the compositor's timeline belongs to the
/// PRIMARY and the overlay only has to deliver frames at all. Its SOURCE caps,
/// though, are pinned to the session's exact rate by the ordinary capture
/// resolution (`resolve_input_kind` → `InputKind::*{ framerate }` → the
/// `image/jpeg`/`video/x-h264`/raw capsfilter directly downstream of the source),
/// and a camera that does not advertise that exact FRACTION refuses the leg at
/// `v4l2src` — upstream of `videorate`, which never gets to absorb anything.
///
/// Board-proven on a Logitech BRIO at 3840×2160: its probed ladder is
/// `image/jpeg … framerate={30/1,24/1,20/1,15/1,10/1,15/2,5/1}` and carries no
/// `60000/1001` at ANY geometry, so every 59.94 session refused its secondary
/// while every 30 fps session opened it.
///
/// So the session rate is a CEILING here, not a pin: the highest rate the device
/// advertises at the session geometry that does not exceed it. Three properties
/// follow, and each is why this is not simply an open range:
///
/// - a device that advertises the session rate itself gets byte-identical caps,
///   so the already-working geometries cannot change behaviour;
/// - the chosen rate is never ABOVE the session's, so a secondary can never cost
///   more capture/decode bandwidth than it does today;
/// - a device advertising no usable rate keeps the session rate, so the operator
///   still gets the honest `negotiation_failed` rather than a silently different
///   mode.
pub(super) fn secondary_source_framerate(
    device: &DiscoveredDevice,
    overrides: &Overrides,
) -> Option<Framerate> {
    let session = overrides.framerate?;
    let ceiling = rate_value(session.fraction())?;
    let geometry = overrides.resolution.map(Resolution::dims);
    let rates_of = |entries: &mut dyn Iterator<Item = &CapsEntry>| -> Vec<String> {
        entries
            .flat_map(|entry| entry.framerates.iter().cloned())
            .collect()
    };
    // Prefer the rates of the modes this session could actually select. The
    // cached ladder cannot always answer that: `CapsEntry` holds ONE width, so a
    // v4l2 structure advertising a LIST (the board's BRIO offers `image/jpeg
    // width={4096,3840} height=2160`) contributes no entry at that geometry at
    // all. Falling back to the whole device's ladder keeps the question the same
    // one — "does this camera produce the session rate anywhere?" — instead of
    // silently reinstating the pin whenever discovery could not spell a mode.
    let mut advertised = rates_of(&mut device.caps_entries.iter().filter(|entry| {
        geometry.is_some_and(|(w, h)| entry.width == Some(w) && entry.height == Some(h))
    }));
    if advertised.is_empty() {
        advertised = rates_of(&mut device.caps_entries.iter());
    }
    if advertised.is_empty() {
        return Some(session);
    }
    FRAMERATES_DESCENDING
        .into_iter()
        .find(|candidate| {
            rate_value(candidate.fraction()).is_some_and(|value| value <= ceiling)
                && advertised
                    .iter()
                    .any(|rate| rate_value(rate) == rate_value(candidate.fraction()))
        })
        .or(Some(session))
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
