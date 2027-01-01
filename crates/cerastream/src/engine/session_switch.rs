//! Session-owned roster shared by status, query and manual-switch admission.

use cerastream_core::graph::config_mapping::framerate_to_wire;
use cerastream_core::switching::SourceState;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::CompositionConfig;
use cerastream_ipc::session_switch::{
    ListSwitchTargetsResult, SessionSwitchTarget, SessionSwitchTargetKind,
};
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;
use std::sync::Arc;

use super::capture::source_mode::SourceModeClass;
use super::capture_resilience::recovery_lanes::{rank_failover_candidates, FailoverCandidate};
use super::pattern::Ticket;
use super::probe::caps_mode;
use super::{Leg, Session, STANDBY_LEG_ID};

pub(super) fn negotiated_capture_mode(leg: &Leg) -> Option<(u32, u32, f64)> {
    // Read the source's sticky caps before decode, scaling and retiming, not the capture plan.
    let caps = leg.elements.first()?.static_pad("src")?.current_caps()?;
    caps_mode(&caps)
}

/// The camera leg a lost camera hands the program to, best first. `None` when there
/// is no camera left.
pub(super) fn failover_leg(legs: &[Leg], intent: Option<&str>) -> Option<String> {
    ranked(legs, intent, |_| true)
}

fn ranked(legs: &[Leg], intent: Option<&str>, eligible: impl Fn(&Leg) -> bool) -> Option<String> {
    let candidates: Vec<_> = legs
        .iter()
        .enumerate()
        .filter(|(_, l)| eligible(l))
        .map(|(discovery_index, leg)| FailoverCandidate {
            id: leg.id.clone(),
            is_intent: intent == Some(leg.id.as_str()),
            is_capture: leg.is_capture,
            is_standby: false,
            class: leg
                .source_mode
                .map_or(SourceModeClass::Unusable, |mode| mode.class),
            source_fps: leg
                .source_mode
                .map_or(0.0, |mode| framerate_to_wire(mode.framerate)),
            discovery_index,
        })
        .collect();
    rank_failover_candidates(&candidates).into_iter().next()
}

impl Session {
    pub(super) fn pattern(&self, id: &str) -> Option<&Arc<super::pattern::Pattern>> {
        self.picture.patterns.iter().find(|p| p.id == id)
    }

    /// Record that the program shows `id`, and stop the test picture it showed before.
    pub(super) fn switched(&mut self, id: &str) {
        if let Some(left) = self.pattern(&self.active).filter(|left| left.id != id) {
            left.stop(&self.native.steps());
            // Ready no longer: it starts again before it can be shown.
            let left = left.id;
            if let Err(error) = self
                .switch_engine
                .remove_source(left)
                .and_then(|_| self.switch_engine.add_source(left))
            {
                cerastream_core::jlog!(Error, "test picture {left} was not reset: {error}");
            }
        }
        self.record_active_input(id);
    }

    fn intent(&self) -> Option<&str> {
        self.cameras.home_id()
    }

    pub(super) fn warming_spare(&self, now: std::time::Instant) -> Option<String> {
        ranked(&self.legs, self.intent(), |leg| {
            leg.is_capture && leg.id != self.active && self.picture.graph.fresh(&leg.sink_pad, now)
        })
    }

    /// The camera that takes over from the one on air, before that one is dropped.
    pub(super) fn other_camera(&self) -> Option<String> {
        ranked(&self.legs, self.intent(), |leg| leg.id != self.active)
    }

    pub(crate) fn select_failover_leg(&self) -> Option<String> {
        if self.picture.graph.state.lock().provisional {
            return self.warming_spare(std::time::Instant::now());
        }
        failover_leg(&self.legs, self.intent())
    }

    fn switchable_leg(&self, leg: &Leg) -> bool {
        // The passive standby leg is real, linked and pre-rolled like any other
        // leg, but it must never be an operator-visible or automatic switch
        // target — a `switch-input` to it answers the same refusal as an
        // unknown id (`switch_target_pad` returns `None`, same as everyone else).
        if leg.id == STANDBY_LEG_ID {
            return false;
        }
        let Some(switch) = &self.switch else {
            // The inset in place of the main camera can become that one.
            return self.covering() && leg.id == self.active;
        };
        leg.sink_pad.parent_element().as_ref() == Some(switch)
            && leg.sink_pad.is_linked()
            && self.switch_engine.state(&leg.id).is_some_and(|state| {
                self.switch_engine.active() == Some(leg.id.as_str())
                    || state == SourceState::Standby
                    || (state == SourceState::Probing && super::pattern::is_pattern(leg))
            })
    }

    pub(super) fn switch_target_pad(&self, id: &str) -> Option<&gst::Pad> {
        self.legs
            .iter()
            .find(|leg| leg.id == id && self.switchable_leg(leg))
            .map(|leg| &leg.sink_pad)
    }

    pub(super) fn switch_targets(&self) -> Vec<SessionSwitchTarget> {
        self.legs
            .iter()
            .filter(|leg| self.switchable_leg(leg))
            .map(|leg| {
                let kind = if leg.is_capture {
                    SessionSwitchTargetKind::Capture
                } else if super::pattern::is_pattern(leg) {
                    SessionSwitchTargetKind::Synthetic
                } else {
                    SessionSwitchTargetKind::Network
                };
                let mode = if leg.is_capture {
                    negotiated_capture_mode(leg)
                } else {
                    None
                };
                SessionSwitchTarget {
                    input_id: leg.id.clone(),
                    kind,
                    source_width: mode.map(|(width, _, _)| width),
                    source_height: mode.map(|(_, height, _)| height),
                    source_framerate: mode.map(|(_, _, rate)| rate),
                }
            })
            .collect()
    }

    pub(super) fn list_switch_targets(&self) -> ListSwitchTargetsResult {
        ListSwitchTargetsResult {
            session_id: Some(self.session_id.clone()),
            active_input: Some(self.active.clone()),
            switch_targets: self.switch_targets(),
        }
    }
}

/// The test pictures that `switch-input` calls wait for, one entry per call. It has a lock of
/// its own: the control server reads it and must not wait for the engine's.
#[derive(Default)]
pub(super) struct WaitingSwitches(Mutex<Vec<&'static str>>);

struct WaitingSwitch<'a>(&'a WaitingSwitches, &'static str);

impl WaitingSwitches {
    pub(super) fn contains(&self, input: &str) -> bool {
        self.0.lock().contains(&input)
    }

    fn enter(&self, picture: &'static str) -> WaitingSwitch<'_> {
        self.0.lock().push(picture);
        WaitingSwitch(self, picture)
    }
}

impl Drop for WaitingSwitch<'_> {
    fn drop(&mut self) {
        let mut waiting = self.0 .0.lock();
        if let Some(entry) = waiting.iter().position(|picture| *picture == self.1) {
            waiting.swap_remove(entry);
        }
    }
}

impl super::Engine {
    /// Put the operator's choice on air: at once, except a test picture, which has to
    /// deliver first. The program keeps what it shows meanwhile. The wait ends when a newer
    /// choice, a Stop or a settings change takes over, and the picture stops with it.
    pub(super) async fn select_input(
        &self,
        params: &super::SwitchInputParams,
    ) -> Result<Arc<Mutex<super::SwitchMetrics>>, EngineError> {
        let (graph, ticket) = {
            let mut inner = self.inner.lock();
            match inner.start_picture(&params.input_id) {
                Some(started) => started,
                None => return inner.switch_live_input(params, &self.known_good),
            }
        };
        let _waiting = self.waiting_switches.enter(ticket.picture());
        let waited = ticket.wait(|| self.inner.lock().same_graph(&graph)).await;
        let shown = match waited {
            Ok(()) => {
                let mut inner = self.inner.lock();
                inner
                    .same_graph(&graph)
                    .and_then(|_| ticket.check())
                    .and_then(|_| inner.switch_live_input(params, &self.known_good))
                    .inspect(|_| ticket.commit())
            }
            Err(error) => Err(error),
        };
        shown.inspect_err(|error| {
            cerastream_core::jlog!(Warning, "switch-input -> {}: {error}", params.input_id);
        })
    }
}

impl super::Inner {
    /// Begin the test picture `id` names, unless it is on air. `None` leaves the
    /// choice, or its refusal, to [`Self::switch_live_input`]. Either way it replaces a
    /// choice that still waits for its picture. A graph that never played starts the
    /// picture when it launches.
    fn start_picture(&self, id: &str) -> Option<(Arc<super::launch_watch::Watch>, Ticket)> {
        let session = self.session.as_ref()?;
        if self.intent.route_reserved || session.switch_target_pad(id).is_none() {
            return None;
        }
        let steps = session.native.steps();
        for other in session.picture.patterns.iter().filter(|p| p.id != id) {
            other.supersede(&steps);
        }
        let playing = session.pipeline.current_state() != gst::State::Null;
        let pattern = session
            .pattern(id)
            .filter(|pattern| playing && !pattern.on_air())?;
        Some((session.picture.graph.clone(), pattern.start(steps)))
    }

    /// Whether the stream a picture was picked for still goes on.
    fn same_graph(&self, graph: &Arc<super::launch_watch::Watch>) -> Result<(), EngineError> {
        if self.intent.route_reserved {
            return Err(EngineError::AlreadyStreaming);
        }
        let session = self.session.as_ref();
        let same = session.is_some_and(|s| Arc::ptr_eq(&s.picture.graph, graph));
        (same && !self.operator_stop_matched())
            .then_some(())
            .ok_or(EngineError::NotStreaming)
    }

    /// A switch is acknowledged only if it owns the live pad. Once teardown
    /// is admitted the replacement owns it through its outcome gate.
    pub(super) fn switch_live_input(
        &mut self,
        params: &super::SwitchInputParams,
        known_good: &Mutex<super::change_policy::KnownGood>,
    ) -> Result<std::sync::Arc<parking_lot::Mutex<super::SwitchMetrics>>, super::EngineError> {
        use super::{EngineError, SessionMode};
        use std::time::Instant;

        if self.intent.route_reserved {
            return Err(EngineError::AlreadyStreaming);
        }
        // Resolve Auto before pick_live replaces the old camera places.
        let layout = self.intent.intended.as_ref().and_then(|base| {
            if !self.covering_layout() {
                return None;
            }
            let mut layout = base.composition.clone()?;
            if params.input_id != layout.secondary_input_id {
                return None;
            }
            let main = self.layout_main(base)?;
            main.clone_into(&mut layout.secondary_input_id);
            Some((layout, self.cameras().identity(main)))
        });
        let session = self.session.as_mut().ok_or(EngineError::NotStreaming)?;
        if session.covering() && params.input_id == session.active {
            // It is on air already. It takes the lead of the pair, and picking it once more changes nothing.
            let metrics = Arc::clone(&session.metrics);
            if layout.is_some() {
                self.take_lead(&params.input_id, layout);
            }
            return Ok(metrics);
        }
        // Passthrough and composition deliberately have no program switch;
        // each refuses this unrelated actuator with its own stable remedy.
        let Some(switch) = session.switch.clone() else {
            let reason = match session.mode {
                SessionMode::Passthrough => {
                    "passthrough-restart-required: switch-input is unavailable during a \
                     same-codec passthrough stream; restart the stream to change source"
                }
                SessionMode::Composition => {
                    "composition-restart-required: switch-input does not change composition; \
                     use change-config.composition to replace the secondary input"
                }
                SessionMode::Transcode => {
                    "switch-input unavailable: transcode session has no video switch"
                }
            };
            return Err(EngineError::ParamsInvalid(reason.to_string()));
        };
        let pad = session
            .switch_target_pad(&params.input_id)
            .cloned()
            .ok_or_else(|| EngineError::DeviceNotFound(params.input_id.clone()))?;
        let mut next_switch = session.switch_engine.clone();
        if session.pattern(&params.input_id).is_some()
            && next_switch.state(&params.input_id) == Some(SourceState::Probing)
        {
            next_switch
                .pre_rolled(&params.input_id)
                .map_err(|e| EngineError::Internal(format!("test picture: {e}")))?;
        }
        next_switch
            .switch_to(&params.input_id)
            .map_err(|e| EngineError::Internal(format!("switch: {e}")))?;
        {
            let mut m = session.metrics.lock();
            let pre = m.last_buffer.unwrap_or_else(Instant::now);
            super::launch_watch::Selection::begin(&switch, &pad)?.apply()?;
            m.pending = Some((pad.name().into(), pre));
        }
        session.switch_engine = next_switch;
        if session.active == STANDBY_LEG_ID {
            session.leave_standby();
        }
        session.switched(&params.input_id);
        // Only a committed choice supersedes an unfinished layout cut.
        // Stop can clear the return request without choosing a picture.
        let graph = &session.picture.graph;
        if layout.is_none() && graph.state.lock().layout_revision.take().is_some() {
            graph.finish();
            known_good.lock().forget_candidate();
        }
        let metrics = Arc::clone(&session.metrics);
        self.take_lead(&params.input_id, layout);
        Ok(metrics)
    }

    /// The operator put the camera `id` on air. In a `layout` that waits for its main camera it is that
    /// one from now on.
    fn take_lead(&mut self, id: &str, layout: Option<(CompositionConfig, Option<String>)>) {
        if let Some(session) = self.session.as_mut() {
            session.note_operator_switch(id);
            if layout.is_some() {
                // It is the main camera now, so its own time counts for the return too.
                super::rate_adapt::count_as_back(session, id);
            }
        }
        self.intent.on_switch_input(id);
        let waiting = layout.map(|(layout, left)| {
            if let Some(intended) = self.intent.intended.as_mut() {
                intended.composition = Some(layout);
                intended.format_owner = intended.format_owner.take().or(left);
            }
            cerastream_ipc::events::TransitionKind::Suspend
        });
        self.settle_deviation(waiting, 0);
        self.report_suspension();
    }
}
