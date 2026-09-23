//! Session-owned roster shared by status, query and manual-switch admission.

use cerastream_core::switching::SourceState;
use cerastream_ipc::session_switch::{
    ListSwitchTargetsResult, SessionSwitchTarget, SessionSwitchTargetKind,
};
use gstreamer as gst;
use gstreamer::prelude::*;

use super::{Leg, Session, LEG_A, LEG_B};

impl Session {
    fn switchable_leg(&self, leg: &Leg) -> bool {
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
                SessionSwitchTarget {
                    input_id: leg.id.clone(),
                    kind,
                    source_width: None,
                    source_height: None,
                    source_framerate: None,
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
