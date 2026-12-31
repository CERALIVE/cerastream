//! Post-splice capture-leg failures (the mid-stream half of Todo 35): attributing
//! a GStreamer bus `Error` back to the capture leg that raised it, and routing a
//! degradable one through the SAME teardown + `Session::cameras` tracking + calm
//! notice the hotplug rebind already uses.
//!
//! The pre-flight probe (`engine::capture::probe_capture_leg_spec`) protects only
//! the START decision. A leg that PASSES the probe, is spliced, and then fails —
//! the v4l2 buffer-allocation race inside the deliberate double-open window, or a
//! genuine later failure — reached the operator ONLY as the generic
//! `CaptureVideoError` the bus watch publishes for ANY pipeline error, and
//! [`super::Session::cameras`] never had it as lost, so `capture_rebind_tick`'s rejoin
//! machinery could never bring it back: the leg sat in an untracked limbo and every
//! `switch-input` to it answered `device not found`.
//!
//! Switched cameras are attributed at posting by object, even after removal.
//! The name still identifies composition and passthrough errors, and makes
//! secondary errors from a retired leg recognizable without targeting a re-open.
//!
//! The router reaches the live session through the `Arc<Mutex<Inner>>` the engine
//! holds — the bus thread's ONLY access to engine state, and deliberately the SAME
//! lock the run-loop ticks take, so a bus-error degrade and a hotplug degrade are
//! serialized and can never double-process one leg.
//!
//! `docs/notes/capture-leg-resilience.md` records the policy.

use std::sync::atomic;
use std::sync::Arc;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::GraphSpec;
use cerastream_core::sources::DiscoveredDevice;
use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StreamState;
use cerastream_ipc::EventBus;

use super::CameraEdits;
use crate::engine::capture::{capture_leg_spec, CaptureLegBuild, CaptureLegSpecError};
use crate::engine::capture_resilience::capture_degraded_notice;
use crate::engine::capture_resilience::loss_policy::{
    plan_capture_loss, LossDisposition, LossTrigger, SessionShape,
};
use crate::engine::encode::VIDEO_COMPOSITOR_NAME;
use crate::engine::{Inner, Leg, Session, SessionMode};

/// Element-name prefix every capture-leg element carries so a bus `Error` can be
/// attributed back to its leg. The leg id is embedded VERBATIM, which also makes
/// the raw GStreamer log line self-describing — it names `capleg:/dev/video0:0`
/// instead of an anonymous `v4l2src3`.
const CAPTURE_LEG_NAME_PREFIX: &str = "capleg:";

/// The GStreamer name for element `index` of the capture leg serving `leg_id`.
pub(crate) fn capture_leg_element_name(leg_id: &str, index: usize) -> String {
    format!("{CAPTURE_LEG_NAME_PREFIX}{leg_id}:{index}")
}

/// One device's capture-leg spec with the leg-scoped element names already stamped.
/// The SINGLE seam `realize_capture_leg_probed` resolves a spec through, so a leg
/// can never be probed or spliced without attributable names.
pub(crate) fn named_capture_leg_spec(
    build: &CaptureLegBuild,
    device: &DiscoveredDevice,
) -> Result<GraphSpec, CaptureLegSpecError> {
    let mut leg = capture_leg_spec(build, device)?;
    name_capture_leg_elements(&mut leg, &device.id);
    Ok(leg)
}

/// Stamp the leg-scoped names onto a resolved capture-leg spec.
///
/// They ride the SPEC rather than the realized elements because
/// `gst_object_set_name` fails once an object is parented, and `realize_capture_leg`
/// adds each element to the pipeline as it builds it — there is no post-pass window.
pub(crate) fn name_capture_leg_elements(leg: &mut GraphSpec, leg_id: &str) {
    for (index, spec) in leg.elements.iter_mut().enumerate() {
        spec.name = Some(capture_leg_element_name(leg_id, index));
    }
}

/// Recover the capture leg id from a name produced by [`capture_leg_element_name`],
/// or `None` for any other element. The id is taken up to the LAST `:` so an id
/// that itself contains a colon still round-trips.
pub(crate) fn capture_leg_id_from_element_name(name: &str) -> Option<&str> {
    let (id, index) = name
        .strip_prefix(CAPTURE_LEG_NAME_PREFIX)?
        .rsplit_once(':')?;
    let indexed = !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit());
    (!id.is_empty() && indexed).then_some(id)
}

/// Attribute a bus message's `src` object to a capture leg id. GStreamer reports an
/// error against an element or against one of its pads/children, so the ownership
/// chain is walked upward until a name carrying the capture-leg convention is
/// found. Independent of session state by design (see the module note).
pub(crate) fn attribute_bus_error(src: Option<&gst::Object>) -> Option<String> {
    attribute(src).0
}

/// [`attribute_bus_error`], and whether a running layout outlives the error: it names one of
/// its cameras, or the compositor, which the router treats as a loss of the main one.
pub(crate) fn attribute(src: Option<&gst::Object>) -> (Option<String>, bool) {
    let mut current = src.cloned();
    while let Some(object) = current {
        let name = object.name();
        if let Some(id) = capture_leg_id_from_element_name(name.as_str()) {
            return (Some(id.to_string()), true);
        }
        if let Some(id) = passthrough_input_from_element_name(name.as_str()) {
            return (Some(id.to_string()), false);
        }
        if name == VIDEO_COMPOSITOR_NAME {
            return (None, true);
        }
        current = object.parent();
    }
    (None, false)
}

fn passthrough_input_from_element_name(name: &str) -> Option<&str> {
    let (id, index) = name.strip_prefix("passthrough:")?.rsplit_once(':')?;
    (!id.is_empty() && !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// What the session bus watch should do with one pipeline `Error` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusErrorDisposition {
    /// Attributed to ONE live capture leg while at least one other capture leg is
    /// still live: tear it down, record it degraded, publish the calm notice.
    Degrade,
    /// Attributed to a leg already recorded degraded — the first error of the same
    /// failure, or a concurrent hotplug reconcile, already handled it. Publish
    /// nothing: the calm notice is already out and the raw error would undo it.
    AlreadyDegraded,
    /// Not degradable: not leg-scoped at all (encoder, mux, transport, audio), or
    /// the failing leg is the ONLY live capture leg. The generic
    /// `CaptureVideoError` is published verbatim — the unchanged existing path.
    Surface,
    /// Composition only: the compositor refused a frame, or its PRIMARY leg
    /// failed. Both are ONE fault against the primary, and both take the whole
    /// composition graph down with them.
    CompositionFault,
    /// Todo 7: attributed to the LAST live real capture leg in a non-composition
    /// session — the program falls over to the passive standby leg instead of
    /// surfacing the raw error, exactly as a hotplug vanish or an HDMI source
    /// change of the last camera also does (same `plan_capture_loss` decision).
    EnterStandby,
    PassthroughSourceLost,
}

/// One session's view of a bus `Error`, as the composition-aware planner needs it.
pub(crate) struct SessionBusError<'a> {
    pub mode: SessionMode,
    /// The composition's PRIMARY input id, or `None` outside composition mode.
    pub composition_primary: Option<&'a str>,
    /// Whether this session's compositor has already refused a frame.
    pub composition_down: bool,
    /// Whether the message's `src` chain reaches this session's compositor.
    pub composition_origin: bool,
    pub leg: Option<&'a str>,
    pub live_capture_ids: &'a [String],
    pub degraded_ids: &'a [String],
}

/// Decide a bus error's disposition for one session.
///
/// Outside composition this is [`plan_bus_error`] verbatim. Inside it, the two
/// compositor inputs are not independent sources: `sink_0` is the program and
/// `sink_1` is an overlay, and an aggregator that has refused a frame marks ALL
/// of its sink pads failed. So a compositor refusal and a primary-leg error are
/// the SAME fault, every later leg error is that fault's consequence, and only a
/// secondary failure against a healthy compositor is an independent event.
fn plan_session_bus_error(input: &SessionBusError<'_>) -> BusErrorDisposition {
    let (SessionMode::Composition, Some(primary)) = (input.mode, input.composition_primary) else {
        // Non-composition (Switching; Passthrough never attributes a leg here —
        // see `Session::live_capture_ids` and the module note): route through
        // the SAME `plan_capture_loss` every trigger uses, so a bus error, a
        // hotplug vanish and an HDMI source change agree about when the last
        // real camera enters standby versus an ordinary degrade.
        let shape = match input.mode {
            SessionMode::Passthrough => SessionShape::Passthrough,
            SessionMode::Transcode | SessionMode::Composition => SessionShape::Switching,
        };
        return match plan_capture_loss(
            LossTrigger::BusError,
            input.leg,
            &shape,
            input.live_capture_ids,
            input.degraded_ids,
        ) {
            LossDisposition::EnterStandby => BusErrorDisposition::EnterStandby,
            LossDisposition::PassthroughSourceLost => BusErrorDisposition::PassthroughSourceLost,
            LossDisposition::Degrade => BusErrorDisposition::Degrade,
            LossDisposition::AlreadyDegraded => BusErrorDisposition::AlreadyDegraded,
            LossDisposition::Surface
            | LossDisposition::CompositionPrimaryLost
            | LossDisposition::CompositionSecondaryLost => BusErrorDisposition::Surface,
        };
    };
    if input.composition_down {
        return BusErrorDisposition::AlreadyDegraded;
    }
    match input.leg {
        Some(id) if id == primary => BusErrorDisposition::CompositionFault,
        // The compositor names no capture leg: it is `video_compositor`, not a
        // `capleg:` element. Only ITS refusals are a composition fault — an
        // encoder or mux error is still an engine error and must surface.
        None if input.composition_origin => BusErrorDisposition::CompositionFault,
        leg => plan_bus_error(leg, input.live_capture_ids, input.degraded_ids),
    }
}

/// Decide a bus error's disposition. The degrade rule mirrors
/// [`super::capture_resilience::plan_capture_start`]: a capture leg may be dropped
/// ONLY while another REAL capture leg survives. The always-present test-pattern
/// legs are not in `live_capture_ids`, so a stream that requested a real capture can
/// never be silently reduced to colour bars — the only-source failure stays a
/// surfaced error exactly as before.
pub(crate) fn plan_bus_error(
    leg: Option<&str>,
    live_capture_ids: &[String],
    degraded_ids: &[String],
) -> BusErrorDisposition {
    let Some(id) = leg else {
        return BusErrorDisposition::Surface;
    };
    if degraded_ids.iter().any(|d| d == id) {
        return BusErrorDisposition::AlreadyDegraded;
    }
    // An id that is neither live nor degraded is a leg this session does not own:
    // fail closed and surface it rather than silently swallow an unknown failure.
    if !live_capture_ids.iter().any(|l| l == id) {
        return BusErrorDisposition::Surface;
    }
    if live_capture_ids.iter().any(|l| l != id) {
        BusErrorDisposition::Degrade
    } else {
        BusErrorDisposition::Surface
    }
}

/// The seam the session's bus thread routes a pipeline `Error` through. It holds
/// the SAME `Inner` mutex the engine's own run-loop ticks lock, so a bus-error
/// degrade and a concurrent `capture_rebind_tick` degrade are serialized by one
/// lock and cannot double-process a leg — whichever runs second finds the id
/// already lost and publishes nothing.
#[derive(Clone, Default)]
pub(crate) struct CaptureErrorRouter {
    inner: Option<Arc<Mutex<Inner>>>,
    /// The bus of the one graph whose errors this router acts on.
    graph: Option<gst::Bus>,
    kept: Option<Arc<crate::engine::mic_routes::CaptureRelease>>,
}

struct Cause {
    leg: Option<String>,
    egress: bool,
    composition: bool,
}

impl CaptureErrorRouter {
    pub(in crate::engine) fn dispatch_losses(&self) -> Vec<Event> {
        let Some(inner) = &self.inner else {
            return Vec::new();
        };
        let live = |guard: &Inner| {
            !guard.operator_stop_matched()
                && guard.session.as_ref().is_some_and(|s| {
                    s.pipeline.bus() == self.graph && !s.picture.graph.state.lock().provisional
                })
        };
        let read = {
            let guard = inner.lock();
            if !live(&guard) {
                return Vec::new();
            }
            guard.session.as_ref().and_then(Session::reserve_sources)
        };
        if let Some(read) = read {
            read.poll();
        }
        let mut edits = CameraEdits::held_by(self.kept.as_ref());
        let events = {
            let mut guard = inner.lock();
            if !live(&guard) {
                return Vec::new();
            }
            let session = guard.session.as_mut();
            let events = session.map(|s| s.consume_losses(&mut edits));
            guard.settle_cover();
            events.unwrap_or_default()
        };
        edits.run(
            self.kept.as_deref(),
            Some((inner, crate::engine::authority::CutIn::Camera)),
        );
        events
    }

    pub(in crate::engine) fn new(inner: Arc<Mutex<Inner>>, graph: gst::Bus) -> Self {
        Self {
            inner: Some(inner),
            graph: Some(graph),
            kept: None,
        }
    }

    pub(in crate::engine) fn with_kept(
        mut self,
        kept: Arc<crate::engine::mic_routes::CaptureRelease>,
    ) -> Self {
        self.kept = Some(kept);
        self
    }

    /// Test entry: the router of the live session's own graph.
    #[cfg(test)]
    pub(in crate::engine) fn live(inner: Arc<Mutex<Inner>>) -> Self {
        let graph = inner
            .lock()
            .session
            .as_ref()
            .and_then(|session| session.pipeline.bus());
        Self {
            inner: Some(inner),
            graph,
            kept: None,
        }
    }

    pub(crate) fn publish_eos(&self, pipeline_bus: &gst::Bus, bus: &EventBus) {
        // Hold the authority check through publication: teardown may have
        // detached this graph even if its bus worker already dequeued EOS.
        let active = self.inner.as_ref().map(|inner| inner.lock());
        if active.as_ref().is_some_and(|inner| {
            inner.state != StreamState::Streaming
                || inner
                    .session
                    .as_ref()
                    .and_then(|session| session.pipeline.bus())
                    .as_ref()
                    != Some(pipeline_bus)
        }) {
            return;
        }
        bus.publish(Event::status(StreamState::Idle, false, None));
    }

    pub(in crate::engine) fn route_srt_sound(&self) -> Option<Event> {
        let mut guard = self.inner.as_ref()?.lock();
        if guard.change_in_flight || guard.operator_stop_matched() {
            return None;
        }
        let session = guard.session.as_mut()?;
        if session.pipeline.bus() != self.graph {
            return None;
        }
        session.try_srt_return(std::time::Instant::now())
    }

    pub(in crate::engine) fn route_ingest_end(&self, src: Option<&gst::Object>) -> Option<Event> {
        let pad = src?.downcast_ref::<gst::Pad>()?;
        let inner = self.inner.as_ref()?;
        let mut guard = inner.lock();
        if guard.operator_stop_matched() {
            return None;
        }
        let session = guard.session.as_mut()?;
        if session.pipeline.bus() != self.graph {
            return None;
        }
        let id = session
            .legs
            .iter()
            .find(|leg| &leg.sink_pad == pad)?
            .id
            .clone();
        let mut edits = CameraEdits::default();
        // Ingest has no camera rejoin lane. Leave the ended branch owned by
        // the graph until Stop, but retire it from the selectable roster.
        edits.remove(session, &id, false);
        if session.active == id && session.set_active_leg(super::STANDBY_LEG_ID, &mut edits) {
            session.standby_since = Some(std::time::SystemTime::now());
        }
        drop(guard);
        edits.run(None, Some((inner, crate::engine::authority::CutIn::Camera)));
        Some(raw_capture_error("network ingest ended"))
    }

    /// Single-notice fixture entry; the bus publishes the complete batch.
    #[cfg(test)]
    pub(crate) fn route(&self, src: Option<&gst::Object>, reason: &str) -> Option<Event> {
        self.route_events(src, reason).into_iter().next()
    }

    /// One pipeline error can coincide with independent HDMI changes.
    /// A degradable capture-leg error is TORN DOWN AND RECORDED by this
    /// call before its calm notice is returned, so the leg is handed to the
    /// existing rejoin machinery in the same critical section that suppresses the
    /// raw error. A detached router (no engine state, e.g. a bus-only unit test)
    /// always surfaces the raw error — the pre-fix behavior.
    pub(crate) fn route_events(&self, src: Option<&gst::Object>, reason: &str) -> Vec<Event> {
        let Some(inner) = self.inner.as_ref() else {
            return vec![raw_capture_error(reason)];
        };
        let leg = attribute_bus_error(src);
        let (pipeline, generation, composition, read) = {
            let guard = inner.lock();
            let Some(session) = guard.session.as_ref() else {
                return vec![raw_capture_error(reason)];
            };
            if session.pipeline.bus() != self.graph {
                return Vec::new();
            }
            let graph = &session.picture.graph;
            if let Some(open) = graph.source(src) {
                if !graph.loss(open, reason.to_owned()) {
                    return Vec::new();
                }
                drop(guard);
                return self.dispatch_losses();
            }
            if session.switch.is_some() && session.picture.real() && leg.is_some() {
                let owned = session.legs.iter().find(|l| Some(&l.id) == leg.as_ref());
                if let Some(leg) = owned {
                    if !leg.elements.iter().any(|e| names_element(src, e)) {
                        return vec![raw_capture_error(reason)];
                    }
                }
            }
            let composition = session
                .composition
                .as_ref()
                .is_some_and(|comp| names_element(src, &comp.element));
            (
                session.pipeline.clone(),
                session.session_id.clone(),
                composition,
                (leg.is_some() || composition)
                    .then(|| session.reserve_sources())
                    .flatten(),
            )
        };
        if pipeline.bus() != self.graph {
            return Vec::new();
        }
        if let Some(read) = read {
            read.poll();
        }
        let cause = Cause {
            egress: leg.is_none() && names_egress_leg(src),
            composition,
            leg,
        };
        let mut guard = inner.lock();
        let Some(session) = guard
            .session
            .as_ref()
            .filter(|session| session.session_id == generation && session.pipeline == pipeline)
        else {
            return Vec::new();
        };
        let mut edits = CameraEdits::held_by(self.kept.as_ref());
        let reconcile = (cause.leg.is_some() || composition) && !guard.operator_stop_matched();
        // Latch a primary fault before secondary fallout. A change on
        // the primary itself takes precedence over its driver error.
        let primary_first = session.composition.as_ref().is_some_and(|comp| {
            (composition || cause.leg.as_ref() == Some(&comp.primary_input_id))
                && !session
                    .picture
                    .graph
                    .state
                    .lock()
                    .changed
                    .contains_key(&comp.primary_input_id)
        });
        let drain = |inner: &mut Inner, edits: &mut CameraEdits| {
            inner
                .session
                .as_mut()
                .map(|s| s.consume_losses(edits))
                .unwrap_or_default()
        };
        let mut events = Vec::new();
        if reconcile && !primary_first {
            events = drain(&mut guard, &mut edits);
        }
        events.extend(Self::plan_error(&mut guard, src, reason, cause, &mut edits));
        if reconcile && primary_first {
            events.extend(drain(&mut guard, &mut edits));
        }
        guard.settle_cover();
        drop(guard);
        edits.run(
            self.kept.as_deref(),
            Some((inner, crate::engine::authority::CutIn::Camera)),
        );
        events
    }

    fn plan_error(
        guard: &mut Inner,
        src: Option<&gst::Object>,
        reason: &str,
        cause: Cause,
        edits: &mut CameraEdits,
    ) -> Option<Event> {
        let Cause {
            leg,
            egress,
            composition,
        } = cause;
        let stopped = guard.operator_stop_matched();
        let Some(session) = guard.session.as_mut() else {
            return Some(raw_capture_error(reason));
        };
        // The compositor reports only faults of its own, also while the link is down.
        let link_down = !composition && session.egress.down.load(atomic::Ordering::Acquire);
        if leg.is_none() && (egress || link_down) {
            return Some(egress_transport_error(reason));
        }
        // A matched Stop leaves this graph's cameras to its retirement.
        if stopped && (leg.is_some() || composition) {
            return None;
        }
        // The change that opened this camera answers for it.
        if let Some(layout) = session.composition.as_mut() {
            let new = layout.incoming.as_mut();
            if let Some(new) = new.filter(|new| new.opened.raised(src)) {
                new.lost = true;
                return None;
            }
            if layout.closed.raised(src) {
                return None;
            }
            // An ID on air can also name an earlier open of that camera.
            let mut legs = session.legs.iter();
            let on_air = legs.find(|own| Some(&own.id) == leg.as_ref());
            let other = |own: &Leg| !own.elements.iter().any(|e| names_element(src, e));
            if session.picture.real() && on_air.is_some_and(other) {
                return Some(raw_capture_error(reason));
            }
        }
        let id = leg.as_deref();
        if let Some(event) = id.and_then(|id| session.lose_cover(id, reason, edits)) {
            return Some(event);
        }
        let live = if session.mode == SessionMode::Passthrough {
            vec![session.active.clone()]
        } else {
            session.live_capture_ids()
        };
        let plan = plan_session_bus_error(&SessionBusError {
            mode: session.mode,
            composition_primary: session
                .composition
                .as_ref()
                .map(|composition| composition.primary_input_id.as_str()),
            composition_down: session
                .composition
                .as_ref()
                .is_some_and(|composition| composition.is_down()),
            composition_origin: composition,
            leg: leg.as_deref(),
            live_capture_ids: &live,
            degraded_ids: &session.cameras.lost(),
        });
        match plan {
            BusErrorDisposition::PassthroughSourceLost => {
                let Some(id) = leg else {
                    return Some(raw_capture_error(reason));
                };
                session.passthrough_lost = true;
                if guard.intent.pending.is_some()
                    || guard.change_in_flight
                    || super::super::passthrough_suspend::request_passthrough_suspend(guard, &id)
                {
                    None
                } else {
                    Some(raw_capture_error(reason))
                }
            }
            BusErrorDisposition::CompositionFault => {
                let event = if composition {
                    session.fault_composition(reason, edits)
                } else {
                    session.lose_main(reason, edits)
                };
                event.or_else(|| Some(raw_capture_error(reason)))
            }
            BusErrorDisposition::Surface => Some(raw_capture_error(reason)),
            BusErrorDisposition::AlreadyDegraded => None,
            BusErrorDisposition::EnterStandby => {
                let Some(id) = leg else {
                    return Some(raw_capture_error(reason));
                };
                Some(session.plan_standby(&id, None, edits))
            }
            BusErrorDisposition::Degrade => {
                let Some(id) = leg else {
                    return Some(raw_capture_error(reason));
                };
                session.plan_degrade(&id, edits);
                if session.active == id {
                    session.plan_failover(edits);
                }
                Some(capture_degraded_notice(
                    &id,
                    &format!("capture error mid-stream: {reason}"),
                    None,
                ))
            }
        }
    }
}

/// The generic capture error the bus watch has always published for a pipeline
/// error, retained verbatim for every non-degradable case.
fn raw_capture_error(reason: &str) -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some(reason.to_string()),
        selected: false,
        capture_cause: None,
    }
}

/// GStreamer names of the program EGRESS leg — the muxer and the appsink the
/// transport hangs off (`graph::builder`).
const EGRESS_ELEMENT_NAMES: [&str; 2] = ["appsink", "mux"];

/// Whether a bus message's `src` belongs to the egress leg rather than to any
/// capture source, walking the ownership chain the same way
/// [`attribute_bus_error`] does.
fn names_egress_leg(src: Option<&gst::Object>) -> bool {
    let mut current = src.cloned();
    while let Some(object) = current {
        if EGRESS_ELEMENT_NAMES.contains(&object.name().as_str()) {
            return true;
        }
        current = object.parent();
    }
    false
}

/// Whether a bus message's `src` chain reaches `element` itself. Matched by
/// object IDENTITY, not by name: the session owns the live compositor handle, so
/// nothing else in the graph can impersonate it.
pub(in crate::engine) fn names_element(src: Option<&gst::Object>, element: &gst::Element) -> bool {
    let target: &gst::Object = element.upcast_ref();
    let mut current = src.cloned();
    while let Some(object) = current {
        if &object == target {
            return true;
        }
        current = object.parent();
    }
    false
}

/// An egress-origin bus error, published as the TRANSPORT fault it is
/// (ADR-0009 §9.4).
///
/// `raw_capture_error` maps every non-degradable bus ERROR to `CaptureVideoError`,
/// so an egress-induced "Internal data stream error" reached CeraUI as a *capture*
/// fault — the exact misdiagnosis the PR #75 investigation burned time on
/// (`alsasrc reason error (-5)` first read as an ALSA problem). `SrtConnectionLost`
/// is an EXISTING variant: no new code, no new IPC field. Errors that cannot be
/// attributed to egress keep today's behaviour byte-for-byte.
fn egress_transport_error(reason: &str) -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::SrtConnectionLost,
        source: ProcessErrorSource::Engine,
        reason: Some(reason.to_string()),
        selected: false,
        capture_cause: None,
    }
}

impl Session {
    /// The ids of the live DEVICE-backed capture legs. Test-pattern fallback and
    /// network ingest legs are excluded — they are not real capture sources and
    /// must never make a dying capture leg look degradable.
    pub(super) fn live_capture_ids(&self) -> Vec<String> {
        self.legs
            .iter()
            .filter(|l| l.is_capture)
            .map(|l| l.id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn element_name_round_trips_a_device_path_id() {
        let name = capture_leg_element_name("/dev/video0", 3);
        assert_eq!(name, "capleg:/dev/video0:3");
        assert_eq!(capture_leg_id_from_element_name(&name), Some("/dev/video0"));
    }

    #[test]
    fn element_name_round_trips_an_id_containing_a_colon() {
        // The index is split off the RIGHT, so a colon inside the id survives.
        let name = capture_leg_element_name("hw:CARD=usbaudio", 0);
        assert_eq!(
            capture_leg_id_from_element_name(&name),
            Some("hw:CARD=usbaudio"),
        );
    }

    #[test]
    fn a_foreign_element_name_is_not_a_capture_leg() {
        for name in ["v4l2src3", "mux", "a_delay", "capleg:", "capleg:x:", "x:0"] {
            assert_eq!(
                capture_leg_id_from_element_name(name),
                None,
                "'{name}' must not attribute to a capture leg",
            );
        }
    }

    #[test]
    fn an_unattributable_error_surfaces() {
        // The encoder/mux/transport case: no leg id, so the generic error stands.
        assert_eq!(
            plan_bus_error(None, &ids(&["usb0", "hdmi"]), &[]),
            BusErrorDisposition::Surface,
        );
    }

    #[test]
    fn a_leg_error_with_another_live_capture_leg_degrades() {
        // The repro: the HDMI leg crashes mid-stream while the RØDE leg is live.
        assert_eq!(
            plan_bus_error(Some("hdmi"), &ids(&["usb0", "hdmi"]), &[]),
            BusErrorDisposition::Degrade,
        );
    }

    fn composition<'a>(leg: Option<&'a str>, live: &'a [String]) -> SessionBusError<'a> {
        SessionBusError {
            mode: SessionMode::Composition,
            composition_primary: Some("primary"),
            composition_down: false,
            composition_origin: false,
            leg,
            live_capture_ids: live,
            degraded_ids: &[],
        }
    }

    #[test]
    fn composition_secondary_degrades_on_its_own() {
        let live = ids(&["primary", "secondary"]);
        assert_eq!(
            plan_session_bus_error(&composition(Some("secondary"), &live)),
            BusErrorDisposition::Degrade,
        );
    }

    #[test]
    fn a_composition_primary_error_is_one_composition_fault() {
        let live = ids(&["primary", "secondary"]);
        assert_eq!(
            plan_session_bus_error(&composition(Some("primary"), &live)),
            BusErrorDisposition::CompositionFault,
        );
    }

    #[test]
    fn a_compositor_refusal_names_no_leg_and_is_still_the_composition_fault() {
        let live = ids(&["primary", "secondary"]);
        let mut input = composition(None, &live);
        input.composition_origin = true;
        assert_eq!(
            plan_session_bus_error(&input),
            BusErrorDisposition::CompositionFault,
        );
    }

    #[test]
    fn an_unattributable_error_that_is_not_the_compositor_still_surfaces() {
        // The encoder/mux/transport case inside a composition session: swallowing
        // it would hide a real engine failure behind a capture-recovery loop.
        let live = ids(&["primary", "secondary"]);
        assert_eq!(
            plan_session_bus_error(&composition(None, &live)),
            BusErrorDisposition::Surface,
        );
    }

    #[test]
    fn every_leg_error_after_a_composition_fault_is_a_consequence() {
        // GstAggregator marks EVERY sink pad failed when it refuses a frame, so
        // the untouched secondary posts its own error moments later.
        let live = ids(&["primary", "secondary"]);
        let mut input = composition(Some("secondary"), &live);
        input.composition_down = true;
        assert_eq!(
            plan_session_bus_error(&input),
            BusErrorDisposition::AlreadyDegraded,
        );
    }

    #[test]
    fn the_only_capture_leg_erroring_still_surfaces() {
        // The negative case: no other real source, so the typed failure semantics
        // are preserved — never a silent colour-bars-only stream.
        assert_eq!(
            plan_bus_error(Some("hdmi"), &ids(&["hdmi"]), &[]),
            BusErrorDisposition::Surface,
        );
    }

    #[test]
    fn a_second_error_from_an_already_degraded_leg_publishes_nothing() {
        // Both the source's own error and its queue's follow-up, and the race with
        // a concurrent hotplug teardown, land here.
        assert_eq!(
            plan_bus_error(Some("hdmi"), &ids(&["usb0"]), &ids(&["hdmi"])),
            BusErrorDisposition::AlreadyDegraded,
        );
    }

    #[test]
    fn an_unknown_leg_id_fails_closed() {
        assert_eq!(
            plan_bus_error(Some("cam9"), &ids(&["usb0", "hdmi"]), &[]),
            BusErrorDisposition::Surface,
        );
    }

    #[test]
    fn a_detached_router_surfaces_the_raw_error() {
        let event = CaptureErrorRouter::default().route(None, "boom");
        match event {
            Some(Event::Error { code, reason, .. }) => {
                assert_eq!(code, ProcessErrorCode::CaptureVideoError);
                assert_eq!(reason.as_deref(), Some("boom"));
            }
            other => panic!("expected the raw capture error, got {other:?}"),
        }
    }
}
