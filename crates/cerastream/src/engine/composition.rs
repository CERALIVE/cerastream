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
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::messages::CompositionConfig;

#[cfg(test)]
use super::capture::source_mode::resolve_source_mode;
use super::capture::CaptureLegTarget;
use super::capture_rebind::CaptureRebindCtx;
use super::{Engine, Leg, SwitchMetrics};
use cerastream_core::switching::SwitchEngine;

mod build;
mod live;
#[cfg(test)]
pub(crate) use build::{build_composition_floor_switch, composition_floor_black_leg_spec};
#[cfg(test)]
pub(crate) use live::apply_live_change_with;
pub(crate) use live::CompositionProperty;

pub(super) const COMPOSITOR_FACTORY: &str = "rgacompositor";
pub(super) const PRIMARY_PAD_INDEX: u32 = 0;
pub(super) const SECONDARY_PAD_INDEX: u32 = 1;

/// The in-graph black primary floor (todo 11a): a `fallbackswitch` spliced in
/// front of the compositor's `sink_0`, so the primary leg's own loss/rejoin
/// re-splices onto ITS pads instead of the compositor's request pad directly.
/// See "THE COMPOSITOR'S OUTPUT IS PINNED" in `AGENTS.md` for why an
/// unconstrained aggregator is dangerous here — the floor changes which
/// element the primary feeds, never the pinned program geometry downstream.
pub(super) const COMPOSITION_FLOOR_SWITCH_NAME: &str = "composition_floor_switch";
/// The floor's black leg's capsfilter — named so tests can find it by
/// `pipeline.by_name` and assert its caps match the primary's exactly.
pub(super) const COMPOSITION_FLOOR_BLACK_CAPS_NAME: &str = "composition_floor_black_caps";
/// The floor's two fixed priorities: the real primary always wins over the
/// synthetic black leg while both are healthy (`fallbackswitch` auto-switch
/// semantics — lower priority value is preferred).
pub(super) const FLOOR_PRIMARY_PRIORITY: usize = 0;
pub(super) const FLOOR_BLACK_PRIORITY: usize = 1;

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
    ///
    /// Todo 11: with the in-graph black floor in front of `sink_0`, an ordinary
    /// primary loss no longer reaches the compositor at all (the floor's
    /// `auto-switch` already moved it to black), so `down` is set only by a
    /// GENUINE compositor-origin refusal — see [`Self::floor_active_since`] for
    /// the floor's own, separate latch.
    down: bool,
    /// `Some(since)` while the in-graph black floor (todo 11a) is standing in
    /// for a lost primary — set the instant `fault_composition` degrades the
    /// primary leg (the `fallbackswitch` element has ALREADY moved to its black
    /// pad by the time that disposition is handled; this just records the fact
    /// for reporting and for `composition_suspend`'s grace timer), cleared the
    /// instant the primary rejoins. Never implies [`Self::down`]: the whole
    /// point of the floor is that the compositor keeps receiving frames and
    /// never refuses one, so the secondary's aggregator pad is never disturbed.
    floor_active_since: Option<Instant>,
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
            floor_active_since: None,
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

    pub(super) const fn is_floor_active(&self) -> bool {
        self.floor_active_since.is_some()
    }

    /// When the floor became active, for `composition_suspend`'s grace timer.
    /// `None` while the floor is inactive.
    pub(super) const fn floor_active_since(&self) -> Option<Instant> {
        self.floor_active_since
    }

    pub(super) fn mark_floor_active(&mut self, since: Instant) {
        self.floor_active_since = Some(since);
    }

    pub(super) const fn mark_floor_inactive(&mut self) {
        self.floor_active_since = None;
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
            floor_active_since: None,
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

impl super::Session {
    /// Composition sessions' own `capture` block (todo 11): `capture_state.rs`'s
    /// `Session::capture_status` explicitly excludes composition sessions
    /// ("todos 11/12 give them their own" — see its doc comment), and this is
    /// composition's: `Degraded` while the in-graph black floor is standing in
    /// for the primary or a secondary leg is degraded, `Normal` otherwise.
    /// Composition never reports `CaptureState::Standby` here — a session with
    /// BOTH cameras lost has
    /// already been rebuilt into an ordinary (non-composition) session by
    /// `composition_suspend`'s Suspend transition by the time that would apply,
    /// so this function's caller sees `composition: None` and falls through to
    /// the ordinary `capture_status` instead.
    pub(super) fn composition_capture_status(
        &self,
    ) -> Option<cerastream_ipc::events::CaptureStatus> {
        use cerastream_ipc::events::{CaptureState, CaptureStatus, DegradedInput};
        let composition = self.composition.as_ref()?;
        let state = if composition.is_floor_active() || !self.degraded_inputs.is_empty() {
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
