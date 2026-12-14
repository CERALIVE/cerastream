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
use super::{Leg, Session, LEG_A, LEG_B, STANDBY_LEG_ID};

fn negotiated_capture_mode(leg: &Leg) -> Option<(u32, u32, f64)> {
    // Read the source's sticky caps before decode, scaling and retiming, not the capture plan.
    let caps = leg.elements.first()?.static_pad("src")?.current_caps()?;
    if !caps.is_fixed() {
        return None;
    }
    let caps = caps.structure(0)?;
    let width = u32::try_from(caps.get::<i32>("width").ok()?).ok()?;
    let height = u32::try_from(caps.get::<i32>("height").ok()?).ok()?;
    let rate = caps.get::<gst::Fraction>("framerate").ok()?;
    let fps = f64::from(rate.numer()) / f64::from(rate.denom());
    (width > 0 && height > 0 && fps > 0.0).then_some((width, height, fps))
}

impl Session {
    pub(crate) fn select_failover_leg(&self) -> Option<String> {
        let intent = self
            .rebind
            .as_ref()
            .and_then(|ctx| ctx.operator_active.as_ref());
        let candidates: Vec<_> = self
            .legs
            .iter()
            .enumerate()
            .map(|(discovery_index, leg)| FailoverCandidate {
                id: leg.id.clone(),
                is_intent: intent.is_some_and(|active| active.id == leg.id),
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
