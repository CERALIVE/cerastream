//! Session-owned roster shared by status, query and manual-switch admission.

use cerastream_core::graph::config_mapping::framerate_to_wire;
use cerastream_core::switching::SourceState;
use cerastream_ipc::session_switch::{
    ListSwitchTargetsResult, SessionSwitchTarget, SessionSwitchTargetKind,
};
use gstreamer as gst;
use gstreamer::prelude::*;

use super::capture::source_mode::SourceModeClass;
use super::capture_resilience::recovery_lanes::{rank_failover_candidates, FailoverCandidate};
use super::probe::caps_mode;
use super::{Leg, Session, LEG_A, LEG_B, STANDBY_LEG_ID};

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
    pub(super) fn warming_spare(&self, now: std::time::Instant) -> Option<String> {
        let intent = self
            .rebind
            .as_ref()
            .and_then(|ctx| ctx.operator_active.as_ref());
        ranked(&self.legs, intent.map(|a| a.id.as_str()), |leg| {
            leg.is_capture && leg.id != self.active && self.picture.graph.fresh(&leg.sink_pad, now)
        })
    }

    pub(crate) fn select_failover_leg(&self) -> Option<String> {
        if self.picture.graph.state.lock().provisional {
            return self.warming_spare(std::time::Instant::now());
        }
        let intent = self
            .rebind
            .as_ref()
            .and_then(|ctx| ctx.operator_active.as_ref());
        failover_leg(&self.legs, intent.map(|active| active.id.as_str()))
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
            return false;
        };
        leg.sink_pad.parent_element().as_ref() == Some(switch)
            && leg.sink_pad.is_linked()
            && self.switch_engine.state(&leg.id).is_some_and(|state| {
                self.switch_engine.active() == Some(leg.id.as_str())
                    || state == SourceState::Standby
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
                } else if [LEG_A.0, LEG_B.0].contains(&leg.id.as_str()) {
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

impl super::Inner {
    /// A switch is acknowledged only if it owns the live pad. Once teardown
    /// is admitted the replacement owns it through its outcome gate.
    pub(super) fn switch_live_input(
        &mut self,
        params: &super::SwitchInputParams,
    ) -> Result<std::sync::Arc<parking_lot::Mutex<super::SwitchMetrics>>, super::EngineError> {
        use super::{EngineError, SessionMode};
        use std::sync::Arc;
        use std::time::Instant;

        if self.intent.route_reserved {
            return Err(EngineError::AlreadyStreaming);
        }
        let session = self.session.as_mut().ok_or(EngineError::NotStreaming)?;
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
        next_switch
            .switch_to(&params.input_id)
            .map_err(|e| EngineError::Internal(format!("switch: {e}")))?;
        {
            let mut m = session.metrics.lock();
            let pre = m.last_buffer.unwrap_or_else(Instant::now);
            super::launch_watch::Selection::begin(&switch, &pad)?.apply()?;
            m.pending = Some((params.input_id.clone(), pre));
        }
        session.switch_engine = next_switch;
        if session.active == STANDBY_LEG_ID {
            session.leave_standby();
        }
        session.record_active_input(&params.input_id);
        session.note_operator_switch(&params.input_id);
        let metrics = Arc::clone(&session.metrics);
        self.intent.on_switch_input(&params.input_id);
        self.rate_adapt_restore_pending = false;
        self.rate_adapt_projection = None;
        self.rate_adapt_origin = None;
        self.rate_adapt_dwell = None;
        Ok(metrics)
    }
}
