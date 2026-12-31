//! RK3588 two-leg composition policy and live-control seam.

use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::Arc;
use std::time::Instant;

use cerastream_core::graph::properties::CheckedPropertyExt;
use gst::{glib, prelude::*};
use gstreamer as gst;
use parking_lot::Mutex;

use cerastream_core::graph::properties::preflight_element;
use cerastream_core::graph::ElementSpec;
#[cfg(test)]
use cerastream_core::graph::{Framerate, Overrides};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_hal::platform::Slot;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry, EngineError};
use cerastream_ipc::messages::CompositionConfig;

#[cfg(test)]
use super::capture::source_mode::resolve_source_mode;
use super::capture::CaptureLegTarget;
use super::capture_rebind::{bus_error::names_element, CaptureRebindCtx};
use super::platform_plan::PlatformPlan;
use super::{Engine, Leg, SwitchMetrics};
use cerastream_core::switching::SwitchEngine;

use super::authority::CutIn;

mod build;
mod compensation;
pub(crate) mod geometry;
mod layout_admission;
mod live;
mod readiness;
pub(in crate::engine) use compensation::{ChangeFailure, Restoration};
pub(super) use layout_admission::{admit_edit_step, op, JobCustody, NativeOwner};
#[cfg(test)]
pub(super) use layout_admission::{reach, STEP_HELD};
#[cfg(test)]
pub(super) use live::{INSTALLED_HELD, SWAP_WRITTEN_HELD};
#[cfg(test)]
#[path = "tests/ready_admission.rs"]
mod ready_admission_tests;
#[cfg(test)]
pub(crate) use live::apply_live_change_with;
pub(crate) use live::CompositionProperty;
pub(super) use readiness::probe as readiness;
pub(crate) use readiness::CompositionReadiness;

pub(super) const COMPOSITOR_FACTORY: &str = "rgacompositor";
const INSET_ALONE: &str = "inset-alone";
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
    /// The compositor fills the picture with the inset while there is no main camera to draw.
    pub(super) draws_alone: bool,
    pub(super) cover: Cover,
    pub(super) incoming: Option<Incoming>,
    /// Cameras that are closed: a lost main one and what the last inset change replaced. Their late
    /// errors concern nothing on air.
    pub(super) closed: Opened,
    config: CompositionConfig,
    #[cfg(test)]
    pub(in crate::engine) property_writes: Option<Arc<Mutex<Vec<CompositionProperty>>>>,
}

/// The inset in place of a lost main camera, in the graph that is on air.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Cover {
    Unused,
    /// It fills the picture.
    On,
    /// It did, and the pair or the main camera is back.
    Over,
}

/// Let `compositor` draw the inset alone while it has no main camera to draw, if it is new enough. An older
/// one sends no picture then, and the layout gets a new graph after two seconds.
fn draws_inset_alone(compositor: &gst::Element) -> bool {
    #[cfg(test)]
    if SOFTWARE_COMPOSITOR.load(std::sync::atomic::Ordering::SeqCst) {
        return DRAWS_ALONE.load(std::sync::atomic::Ordering::SeqCst);
    }
    let able = compositor.find_property(INSET_ALONE).is_some()
        && compositor.set_property_checked(INSET_ALONE, true).is_ok();
    if !able {
        cerastream_core::jlog!(Info, "layout: this compositor cannot draw the inset alone");
    }
    able
}

/// One open of a camera, by its elements: an ID can pass to another camera.
#[derive(Default)]
pub(super) struct Opened(Vec<glib::WeakRef<gst::Element>>);

impl Opened {
    pub(super) fn of(elements: &[gst::Element]) -> Self {
        Self(elements.iter().map(ObjectExt::downgrade).collect())
    }

    pub(super) fn also(&mut self, other: Self) {
        self.0.retain(|own| own.upgrade().is_some());
        self.0.extend(other.0);
    }

    pub(super) fn raised(&self, src: Option<&gst::Object>) -> bool {
        let mut elements = self.0.iter().filter_map(glib::WeakRef::upgrade);
        elements.any(|element| names_element(src, &element))
    }
}

/// The new camera of an inset change: open in the graph, but not one of its legs yet.
pub(super) struct Incoming {
    pub(super) opened: Opened,
    /// The old camera, whose own loss can come before the swap.
    pub(super) replaces: Opened,
    pub(super) lost: bool,
    /// It has the old camera's pad, which that one's own loss must leave alone.
    pub(super) placed: bool,
}

pub(super) struct CompositionInputs {
    pub(super) session: CompositionSession,
    pub(super) legs: Vec<Leg>,
    pub(super) capture_targets: BTreeMap<String, CaptureLegTarget>,
    pub(super) cameras: super::stream_cameras::StreamCameras,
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
            draws_alone: draws_inset_alone(&element),
            cover: Cover::Unused,
            element,
            primary_input_id,
            secondary_input_id: config.secondary_input_id.clone(),
            down_since: None,
            incoming: None,
            closed: Opened::default(),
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
            draws_alone: false,
            cover: Cover::Unused,
            incoming: None,
            closed: Opened::default(),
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

    /// The compositor's layout writer, usable once `inner` is released.
    pub(super) fn writer(&self) -> LayoutWriter {
        LayoutWriter {
            element: self.element.clone(),
            #[cfg(test)]
            property_writes: self.property_writes.clone(),
        }
    }
}

/// The compositor's live layout properties. It holds no engine lock, so a setter
/// that waits on the compositor's allocator can run outside `inner`.
pub(in crate::engine) struct LayoutWriter {
    element: gst::Element,
    #[cfg(test)]
    property_writes: Option<Arc<Mutex<Vec<CompositionProperty>>>>,
}

impl LayoutWriter {
    #[cfg(test)]
    pub(in crate::engine) fn is_for(&self, element: &gst::Element) -> bool {
        self.element == *element
    }

    pub(in crate::engine) fn write(
        &self,
        property: CompositionProperty,
    ) -> Result<(), EngineError> {
        #[cfg(test)]
        if let Some(writes) = &self.property_writes {
            hold_write(&self.element);
            panic_write(&self.element);
            let refused = WRITE_REFUSED
                .lock()
                .iter()
                .any(|(at, refused)| at == &self.element && *refused == property);
            if refused {
                if SOFTWARE_COMPOSITOR.load(std::sync::atomic::Ordering::SeqCst) {
                    REFUSED_ON_HOST.lock().push(property);
                }
                return Err(EngineError::Internal(
                    "injected compositor property refusal".into(),
                ));
            }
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

/// How long a held test seam waits to be resumed: longer than any test's own
/// bound, so a red is the test's assertion, never the seam timing out.
#[cfg(test)]
pub(crate) const SEAM_RESUME: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(test)]
pub(in crate::engine) static REFUSED_ON_HOST: Mutex<Vec<CompositionProperty>> =
    Mutex::new(Vec::new());

/// Test seam: refuse every recorded write of exactly this property value on a
/// compositor.
#[cfg(test)]
pub(crate) static WRITE_REFUSED: Mutex<Vec<(gst::Element, CompositionProperty)>> =
    Mutex::new(Vec::new());

/// Test seam: let this many more recorded writes on a compositor through, then
/// panic the next one, once.
#[cfg(test)]
pub(crate) static WRITE_PANIC: Mutex<Vec<(gst::Element, usize)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn panic_write(element: &gst::Element) {
    let due = {
        let mut armed = WRITE_PANIC.lock();
        match armed.iter().position(|(at, _)| at == element) {
            Some(index) if armed[index].1 == 0 => {
                armed.remove(index);
                true
            }
            Some(index) => {
                armed[index].1 -= 1;
                false
            }
            None => false,
        }
    };
    assert!(!due, "injected compositor write panic");
}

/// Test seam: hold the next recorded property write on a compositor, once.
#[cfg(test)]
pub(crate) static WRITE_HELD: Mutex<
    Vec<(
        gst::Element,
        super::internal_transition::RecoveryClearBarrier,
    )>,
> = Mutex::new(Vec::new());

#[cfg(test)]
fn hold_write(element: &gst::Element) {
    let held = {
        let mut held = WRITE_HELD.lock();
        held.iter()
            .position(|(at, _)| at == element)
            .map(|index| held.remove(index).1)
    };
    if let Some((entered, resume)) = held {
        let _ = entered.send(());
        let _ = resume.recv_timeout(SEAM_RESUME);
    }
}

/// Test seam: refuse the next relink of an old secondary camera onto this
/// compositor-side element, once.
#[cfg(test)]
pub(crate) static RELINK_REFUSED: Mutex<Vec<gst::Element>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(in crate::engine) fn relink_refused(sink: &gst::Pad) -> bool {
    let Some(element) = sink.parent_element() else {
        return false;
    };
    let mut refused = RELINK_REFUSED.lock();
    refused
        .iter()
        .position(|at| *at == element)
        .map(|index| refused.remove(index))
        .is_some()
}

/// Test seam: this process builds its layouts with GStreamer's own `compositor`, as a host has no
/// `rgacompositor`. That one has the same pads, but no presets and no DMABuf.
#[cfg(test)]
pub(crate) static SOFTWARE_COMPOSITOR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: that `compositor` fills the picture with the inset like an `rgacompositor` with `inset-alone`.
/// `camera_pictures.rs` does it.
#[cfg(test)]
pub(crate) static DRAWS_ALONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: this engine's READY trials use `spec` instead of the compositor, as on a platform
/// that has one.
#[cfg(test)]
pub(crate) static READY_TRIAL_SPEC: Mutex<Vec<(usize, ElementSpec)>> = Mutex::new(Vec::new());

/// Test seam: hold this engine's next READY trial, a build's or an Apply's, just
/// before it runs, once.
#[cfg(test)]
pub(crate) static READY_TRIAL_HELD: Mutex<
    Vec<(usize, super::internal_transition::RecoveryClearBarrier)>,
> = Mutex::new(Vec::new());

#[cfg(test)]
pub(in crate::engine) fn reach_ready_trial(engine: &Engine) {
    let key = std::ptr::from_ref(engine) as usize;
    let held = {
        let mut held = READY_TRIAL_HELD.lock();
        held.iter()
            .position(|(at, _)| *at == key)
            .map(|index| held.remove(index).1)
    };
    if let Some((entered, resume)) = held {
        let _ = entered.send(());
        tokio::task::block_in_place(|| {
            let _ = resume.recv_timeout(SEAM_RESUME);
        });
    }
}

pub(crate) fn composition_caps(
    output: impl Into<super::encode::OutputGeometry>,
    format: &str,
) -> String {
    let output = output.into();
    let (width, height) = output.size;
    let framerate = output.framerate.fraction();
    let par = cerastream_core::graph::normalization::pixel_aspect(true);
    let memory = "(memory:DMABuf)";
    #[cfg(test)]
    let (memory, format) = if SOFTWARE_COMPOSITOR.load(std::sync::atomic::Ordering::SeqCst) {
        ("", COMPOSITOR_PIXEL_FORMAT)
    } else {
        (memory, format)
    };
    format!(
        "video/x-raw{memory},format={format}{par},width={width},height={height},framerate={framerate},interlace-mode=progressive"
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

/// [`available`] for a caller bound to a stream: the compositor's READY trial
/// runs only once `admit` allows it, and what `admit` returns is held until the
/// probe is back at NULL.
#[cfg(test)]
pub(super) fn available_admitted<A>(
    plan: PlatformPlan,
    admit: impl FnOnce(&gst::Element) -> Result<A, EngineError>,
) -> Result<bool, EngineError> {
    available_admitted_with(plan, &ElementSpec::new(COMPOSITOR_FACTORY), admit)
}

/// A refusal is the caller's own error, never `composition-unsupported`; a trial
/// that fails (`GraphError`) is.
pub(crate) fn available_admitted_with<A>(
    plan: PlatformPlan,
    spec: &ElementSpec,
    admit: impl FnOnce(&gst::Element) -> Result<A, EngineError>,
) -> Result<bool, EngineError> {
    if plan.provider(Slot::Compose).is_err() || gst::init().is_err() {
        return Ok(false);
    }
    Ok(cerastream_core::graph::properties::preflight_element_admitted(spec, admit)?.is_ok())
}

/// A launch's READY trial gate (r18 B5 site 2): the path its admission section
/// registered with the launch's cancel. The trial is refused once a Stop
/// accepted on the identity cuts into that path.
pub(in crate::engine) struct ReadyGate {
    path: Option<CutIn>,
}

impl ReadyGate {
    pub(in crate::engine) fn of(inner: &super::Inner) -> Self {
        Self {
            path: inner.rebuild_cancel.as_ref().map(|(_, path)| *path),
        }
    }

    pub(in crate::engine) fn admit(&self, inner: &super::Inner) -> Result<(), EngineError> {
        if self.path.is_some_and(|path| inner.stop_cuts_in(path)) {
            return Err(EngineError::StartCancelled);
        }
        Ok(())
    }
}

impl Engine {
    /// The READY trial's platform and element: the compositor on this one, or a test's stand-in.
    pub(super) fn ready_trial(&self) -> (PlatformPlan, ElementSpec) {
        #[cfg(test)]
        {
            let key = std::ptr::from_ref(self) as usize;
            let spec = READY_TRIAL_SPEC
                .lock()
                .iter()
                .find(|(engine, _)| *engine == key)
                .map(|(_, spec)| spec.clone());
            if let Some(spec) = spec {
                return (
                    PlatformPlan::new(cerastream_hal::HardwareKind::Rk3588),
                    spec,
                );
            }
        }
        (self.plan, ElementSpec::new(COMPOSITOR_FACTORY))
    }

    /// The composition a stream-bound build or Apply asks for. Its READY trial
    /// runs first, once `admit` allows it; a refusal is the caller's error.
    pub(super) fn resolve_composition<A>(
        &self,
        primary_input_id: Option<&str>,
        config: Option<&CompositionConfig>,
        admit: impl FnOnce(&gst::Element) -> Result<A, EngineError>,
    ) -> Result<Option<CompositionSelection>, EngineError> {
        let Some(config) = config else {
            return Ok(None);
        };
        let (plan, trial) = self.ready_trial();
        let ready = available_admitted_with(plan, &trial, admit)?;
        let devices = self.build_cameras();
        validate_request_with(plan, primary_input_id, config, &devices, ready).map(Some)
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
    geometry::validate(config)?;
    if config
        .alpha
        .is_some_and(|alpha| !alpha.is_finite() || !(0.0..=1.0).contains(&alpha))
    {
        return Err(EngineError::ParamsInvalid(
            "composition alpha must be finite and between 0 and 1".to_string(),
        ));
    }
    Ok(())
}

/// A new inset can be checked even when the main camera is away.
pub(super) fn secondary_camera<'a>(
    primary: Option<&str>,
    id: &str,
    devices: &'a [DiscoveredDevice],
) -> Result<&'a DiscoveredDevice, EngineError> {
    if id.trim().is_empty() || primary == Some(id) {
        return Err(secondary_unavailable(id));
    }
    devices
        .iter()
        .find(|device| device.id == id)
        .ok_or_else(|| secondary_unavailable(id))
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
    let secondary =
        secondary_camera(primary_input_id, &config.secondary_input_id, devices)?.clone();
    let primary = match primary_input_id {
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
        let state = if composition.is_down() || self.cameras.has_lost() {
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
        let lost = self.cameras.lost().into_iter();
        let degraded_inputs = lost
            .map(|input_id| DegradedInput {
                input_id,
                cause: None,
            })
            .collect();
        Some(CaptureStatus {
            state,
            live_inputs,
            degraded_inputs,
            standby_since_ms: None,
            network_auto_resume: None,
            suspension: None,
            transition: None,
            active_source: self.active_source_mode(),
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
