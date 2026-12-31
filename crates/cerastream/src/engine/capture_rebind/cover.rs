//! A layout without its main camera. A compositor that draws the inset alone goes on in the same graph: the
//! inset fills the picture, and the main camera comes back behind it.

use super::*;
use crate::engine::composition::{Cover, Opened};
use crate::engine::Inner;
use cerastream_ipc::events::TransitionKind;

impl Session {
    pub(in crate::engine) fn covering(&self) -> bool {
        let layout = self.composition.as_ref();
        layout.is_some_and(|own| own.cover == Cover::On)
    }

    /// Since when the open camera `id` has sent pictures without a pause.
    pub(in crate::engine) fn sends_since(&self, id: &str) -> Option<Instant> {
        self.leg_pad(id)?;
        self.picture.graph.plays_since(id)
    }

    /// The main camera itself is gone. The next picture shows the inset alone, if the compositor can do
    /// that and the inset sends. Without that it is a fault of the whole layout.
    pub(super) fn lose_main(&mut self, reason: &str, edits: &mut CameraEdits) -> Option<Event> {
        let layout = self.composition.as_ref()?;
        let covers = self.covering()
            || layout.draws_alone
                && !layout.is_down()
                && layout.config().alpha != Some(0.0)
                && self.sends_since(&layout.secondary_input_id).is_some();
        if !covers {
            return self.fault_composition(reason, edits);
        }
        let main = layout.primary_input_id.clone();
        let open = self.legs.iter().find(|leg| leg.id == main);
        let open = open.map(|leg| Opened::of(&leg.elements));
        if let (Some(layout), Some(open)) = (&mut self.composition, open) {
            layout.closed.also(open);
        }
        self.set_cover(Cover::On);
        self.plan_degrade(&main, edits);
        Some(main_lost_notice(&main, reason))
    }

    /// The inset `id` is gone while it fills the picture. A main camera that sends again behind it takes
    /// over. Without one neither is left, and there is nothing to wait for. `None` if it did not fill it.
    pub(super) fn lose_cover(
        &mut self,
        id: &str,
        reason: &str,
        edits: &mut CameraEdits,
    ) -> Option<Event> {
        let layout = self.composition.as_ref().filter(|_| self.covering())?;
        let main = layout.primary_input_id.clone();
        if layout.secondary_input_id != id {
            return None;
        }
        if self.sends_since(&main).is_none() || !self.show_main(edits) {
            self.set_cover(Cover::Over);
            self.composition.as_mut()?.mark_down();
            self.plan_degrade(&main, edits);
        }
        self.plan_degrade(id, edits);
        Some(capture_degraded_notice(id, reason, None))
    }

    /// One step brings back the pair, or the main camera alone if the inset is gone.
    fn show_main(&mut self, edits: &mut CameraEdits) -> bool {
        let main = self.composition.as_ref().map(|own| &own.primary_input_id);
        let pad = main.and_then(|id| self.leg_pad(id)).cloned();
        let shown = pad.is_some_and(|pad| edits.show(self, pad));
        if shown {
            self.set_cover(Cover::Over);
        }
        shown
    }

    /// Whoever fills the picture is the active camera. A main camera that is opened behind the inset stays
    /// hidden.
    pub(in crate::engine) fn set_cover(&mut self, cover: Cover) {
        let Some(layout) = self.composition.as_mut() else {
            return;
        };
        let hides = cover == Cover::On;
        layout.cover = cover;
        let main = layout.primary_input_id.clone();
        let on_air = if hides {
            layout.secondary_input_id.clone()
        } else {
            main.clone()
        };
        if let Some(CaptureLegTarget::Compositor { alpha, .. }) =
            self.capture_targets.get_mut(&main)
        {
            *alpha = hides.then_some(0.0);
        }
        self.record_active_input(&on_air);
    }
}

impl Inner {
    /// The layout waits for its main camera while the inset fills the picture, or while a Switch has given
    /// the cameras other places than its graph has.
    pub(in crate::engine) fn settle_cover(&mut self) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(layout) = session.composition.as_ref() else {
            return;
        };
        if layout.cover == Cover::Unused || layout.is_down() {
            return;
        }
        let leads = self
            .recovery_params()
            .and_then(|own| self.layout_main(own))
            .is_none_or(|main| main == layout.primary_input_id);
        let waits = session.covering() || !leads;
        if waits != (self.intent.projection_kind() == Some(TransitionKind::Suspend)) {
            let since = session.origin.elapsed().as_millis() as u64;
            let kind = if waits {
                TransitionKind::Suspend
            } else {
                TransitionKind::Resume
            };
            self.settle_deviation(Some(kind), since);
            self.report_suspension();
        }
    }

    /// The main camera is back for good. `false` if it leads no more: other places take a new graph.
    pub(in crate::engine) fn uncover(&mut self, edits: &mut CameraEdits) -> bool {
        let main = self.recovery_params().and_then(|own| self.layout_main(own));
        let main = main.map(str::to_owned);
        let shown = self.session.as_mut().is_some_and(|session| {
            let layout = session.composition.as_ref();
            let leads = layout.map(|own| &own.primary_input_id) == main.as_ref();
            leads && session.covering() && session.show_main(edits)
        });
        if shown {
            self.settle_cover();
        }
        shown
    }
}

pub(super) fn main_lost_notice(id: &str, reason: &str) -> Event {
    capture_degraded_notice(id, &format!("composition primary lost: {reason}"), None)
}
