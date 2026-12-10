use std::collections::BTreeMap;

use crate::engine::capture::CaptureLegTarget;
use crate::engine::capture_resilience::{ActiveIntent, OwnedCaptureLegBuild};
use crate::engine::Session;

/// Detached capture recipes survive teardown; old pads and device handles do not.
pub(in crate::engine) struct RetimedCamera {
    active: String,
    selected: Option<ActiveIntent>,
    builds: BTreeMap<String, OwnedCaptureLegBuild>,
    identities: BTreeMap<String, Option<String>>,
}

impl RetimedCamera {
    pub(super) fn snapshot(session: &Session) -> Option<Self> {
        let context = session.rebind.as_ref()?;
        Some(Self {
            active: session.active.clone(),
            selected: context.operator_active.clone(),
            builds: context.builds.clone(),
            identities: context.identities.clone(),
        })
    }

    pub(in crate::engine) fn restore(&self, session: &mut Session) {
        let (Some(context), Some(switch)) = (session.rebind.as_mut(), session.switch.as_ref())
        else {
            return;
        };
        context.operator_active.clone_from(&self.selected);
        for (id, build) in &self.builds {
            if session.legs.iter().any(|leg| leg.id == *id) {
                continue;
            }
            context.builds.insert(id.clone(), build.clone());
            if let Some(identity) = self.identities.get(id) {
                context.identities.insert(id.clone(), identity.clone());
            }
            session
                .capture_targets
                .insert(id.clone(), CaptureLegTarget::Switch(switch.clone()));
            if !session.degraded_inputs.contains(id) {
                session.degraded_inputs.push(id.clone());
            }
        }
        if !session.set_active_leg(&self.active) {
            session.repoint_active_to_first_leg();
        }
    }
}
