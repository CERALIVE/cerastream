use std::{collections::BTreeMap, sync::Arc};

use cerastream_core::sources::{DiscoveredDevice, InputKind};
use cerastream_hal::platform::Quirk;
use cerastream_ipc::{error::CaptureCause, events::Event};

use super::{CameraEdits, CaptureRebindCtx, Engine, Session};
use crate::engine::capture::hdmirx::node::SourceChanges;
use crate::engine::capture_resilience::loss_policy::{
    plan_capture_loss, LossDisposition, LossTrigger,
};
use crate::engine::capture_resilience::{capture_degraded_notice, OwnedCaptureLegBuild};

impl CaptureRebindCtx {
    pub(crate) fn watch_sources<'a>(
        routes: impl Iterator<Item = (&'a DiscoveredDevice, &'a OwnedCaptureLegBuild)>,
    ) -> BTreeMap<String, Arc<SourceChanges>> {
        routes
            .filter_map(|(device, recipe)| {
                let build = recipe.leg_build();
                if !build.plan.quirk(Quirk::SnpsHdmirx) {
                    return None;
                }
                let InputKind::HdmiV4l2 { device: path } =
                    crate::engine::held_devices::leg_input_kind(&build, device).ok()?
                else {
                    return None;
                };
                match SourceChanges::subscribe(&path) {
                    Ok(watch) => Some((device.id.clone(), Arc::new(watch))),
                    Err(error) => {
                        cerastream_core::jlog!(
                            Error,
                            "HDMI source-change subscription unavailable: device={} error={error}",
                            device.id
                        );
                        None
                    }
                }
            })
            .collect()
    }
}

pub(super) struct SourceEvents {
    session_id: String,
    changed: Vec<String>,
    retired: Vec<String>,
}

impl Engine {
    pub(super) fn poll_source_changes(&self) -> Option<SourceEvents> {
        let (session_id, watches) = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref()?;
            (
                session.session_id.clone(),
                session.rebind.as_ref()?.source_changes.clone(),
            )
        };
        let mut events = SourceEvents {
            session_id,
            changed: Vec::new(),
            retired: Vec::new(),
        };
        for (id, watch) in watches {
            match watch.take_changed() {
                Ok(true) => events.changed.push(id),
                Ok(false) => {}
                Err(error) => {
                    cerastream_core::jlog!(
                        Error,
                        "HDMI source-change watch retired: device={id} error={error}"
                    );
                    events.retired.push(id);
                }
            }
        }
        Some(events)
    }
}

impl SourceEvents {
    pub(super) fn apply_to(self, session: &mut Session, edits: &mut CameraEdits) -> Vec<Event> {
        if self.session_id != session.session_id {
            return Vec::new();
        }
        if let Some(ctx) = session.rebind.as_mut() {
            for id in self.retired {
                ctx.source_changes.remove(&id);
            }
        }
        session.apply_source_changes(&self.changed, edits)
    }
}

impl Session {
    pub(super) fn apply_source_changes(
        &mut self,
        changed: &[String],
        edits: &mut CameraEdits,
    ) -> Vec<Event> {
        let mut notices = Vec::new();
        // Todo 7: route through the SAME `plan_capture_loss` bus-error and
        // hotplug vanish use, so a signal change on the last real camera enters
        // standby exactly like the other two triggers do.
        let shape = super::session_shape(self);
        for id in changed {
            let owned = self
                .rebind
                .as_ref()
                .is_some_and(|ctx| ctx.builds.contains_key(id));
            if !owned {
                continue;
            }
            let live = self.live_capture_ids();
            let disposition = plan_capture_loss(
                LossTrigger::SourceChanged,
                Some(id),
                &shape,
                &live,
                &self.degraded_inputs,
            );
            // A new signal is a new recovery episode, not another retry of the
            // old signal, regardless of where it lands.
            if let Some(ctx) = self.rebind.as_mut() {
                ctx.lanes.entry(id.clone()).or_default().reset();
            }
            match disposition {
                LossDisposition::EnterStandby => {
                    notices.push(self.plan_standby(id, Some(CaptureCause::SourceChanged), edits));
                }
                LossDisposition::CompositionPrimaryLost => {
                    if let Some(ctx) = self.rebind.as_mut() {
                        ctx.capture_causes
                            .insert(id.clone(), CaptureCause::SourceChanged);
                    }
                    if let Some(event) =
                        self.fault_composition("HDMI source changed; renegotiating capture", edits)
                    {
                        notices.push(event);
                    }
                }
                _ => {
                    self.plan_degrade(id, edits);
                    // This leg is already gone when the registry reconcile runs.
                    // Select the backup here, including on the bus-error path.
                    if disposition == LossDisposition::Degrade && self.active == *id {
                        self.plan_failover(edits);
                    }
                    if let Some(ctx) = self.rebind.as_mut() {
                        ctx.capture_causes
                            .insert(id.clone(), CaptureCause::SourceChanged);
                    }
                    notices.push(capture_degraded_notice(
                        id,
                        "HDMI source changed; renegotiating capture",
                        Some(CaptureCause::SourceChanged),
                    ));
                }
            }
        }
        notices
    }
}
