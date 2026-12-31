use std::{collections::BTreeMap, sync::Arc};

use cerastream_core::sources::{DiscoveredDevice, InputKind};
use cerastream_hal::platform::Quirk;
use cerastream_ipc::{error::CaptureCause, events::Event};

use super::{CameraEdits, CaptureRebindCtx, Session};
use crate::engine::capture::hdmirx::node::SourceChanges;
use crate::engine::capture_resilience::loss_policy::{
    plan_capture_loss, LossDisposition, LossTrigger,
};
use crate::engine::capture_resilience::{capture_degraded_notice, OwnedCaptureLegBuild};
use crate::engine::launch_watch::{Open, Watch};

const CHANGED: &str = "HDMI source changed; renegotiating capture";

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

pub(in crate::engine) struct Notice {
    watch: Arc<SourceChanges>,
    open: Option<Open>,
    changed: bool,
    retired: bool,
}

pub(in crate::engine) struct Read {
    graph: Arc<Watch>,
    watches: Vec<(String, Notice)>,
}

impl Read {
    pub(in crate::engine) fn poll(self) {
        for (id, mut notice) in self.watches {
            let (changed, error) = notice.watch.poll();
            notice.changed = changed;
            if let Some(error) = error {
                cerastream_core::jlog!(
                    Error,
                    "HDMI source-change watch retired: device={id} error={error}"
                );
                notice.retired = true;
            }
            if changed || notice.retired {
                let mut state = self.graph.state.lock();
                if changed {
                    state.note_camera_loss(notice.open, "source_change", false);
                }
                state.changed.insert(id, notice);
            }
        }
        self.graph.state.lock().readers -= 1;
    }
}

impl Session {
    pub(in crate::engine) fn reserve_sources(&self) -> Option<Read> {
        let sources = &self.rebind.as_ref()?.source_changes;
        if sources.is_empty() {
            return None;
        }
        let graph = self.picture.graph.clone();
        let watches = sources
            .iter()
            .map(|(id, watch)| {
                let open = self.leg_pad(id).and_then(|pad| graph.token(pad));
                (
                    id.clone(),
                    Notice {
                        watch: watch.clone(),
                        open,
                        changed: false,
                        retired: false,
                    },
                )
            })
            .collect();
        let mut state = graph.state.lock();
        if state.retired || state.readers != 0 || !state.changed.is_empty() {
            return None;
        }
        state.readers += 1;
        drop(state);
        Some(Read { graph, watches })
    }

    pub(in crate::engine) fn reconcile_start_losses(&mut self, notices: &mut Vec<Event>) -> bool {
        let sampled = {
            let s = self.picture.graph.state.lock();
            if s.ended || s.retired || s.readers != 0 || !s.has_losses() {
                return false;
            }
            !s.changed.is_empty()
        };
        let before = self.legs.len();
        let mut edits = CameraEdits::default();
        notices.extend(self.consume_losses(&mut edits));
        edits.run(None, None);
        sampled || self.legs.len() < before
    }

    pub(in crate::engine) fn consume_losses(&mut self, edits: &mut CameraEdits) -> Vec<Event> {
        let graph = self.picture.graph.clone();
        let (changes, lost, strict) = {
            let mut s = graph.state.lock();
            if s.readers != 0 || s.retired {
                return Vec::new();
            }
            (
                std::mem::take(&mut s.changed),
                s.lost(),
                s.provisional && s.strict,
            )
        };
        let mut notices = Vec::new();
        for (id, notice) in changes {
            if self.leg_pad(&id).and_then(|pad| graph.token(pad)) != notice.open {
                continue;
            }
            let Some(ctx) = self.rebind.as_mut() else {
                continue;
            };
            if !ctx
                .source_changes
                .get(&id)
                .is_some_and(|w| Arc::ptr_eq(w, &notice.watch))
            {
                continue;
            }
            if notice.retired {
                ctx.source_changes.remove(&id);
            }
            if notice.changed {
                if strict && self.active == id {
                    graph.state.lock().ended = true;
                    continue;
                }
                notices.extend(self.apply_source_changes(&[id], edits));
            }
        }
        for open in lost {
            let Some(leg) = self
                .legs
                .iter()
                .find(|l| graph.token(&l.sink_pad) == Some(open))
            else {
                continue;
            };
            let id = leg.id.clone();
            if strict && self.active == id {
                graph.state.lock().ended = true;
                continue;
            }
            let reason = graph.failure(open);
            cerastream_core::jlog!(Warning, "capture error on {id}: {reason}");
            if self.live_capture_ids().len() == 1 {
                notices.push(self.plan_standby(&id, None, edits));
            } else {
                self.plan_degrade(&id, edits);
                notices.push(capture_degraded_notice(
                    &id,
                    &format!("capture error mid-stream: {reason}"),
                    None,
                ));
            }
        }
        if self.composition.is_none()
            && self.switch.is_some()
            && self.leg_pad(&self.active).is_none()
        {
            self.plan_failover(edits);
        }
        notices
    }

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
                &self.cameras.lost(),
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
                    notices.extend(self.lose_main(CHANGED, edits));
                }
                _ => {
                    if let Some(ctx) = self.rebind.as_mut() {
                        ctx.capture_causes
                            .insert(id.clone(), CaptureCause::SourceChanged);
                    }
                    if let Some(event) = self.lose_cover(id, CHANGED, edits) {
                        notices.push(event);
                        continue;
                    }
                    self.plan_degrade(id, edits);
                    notices.push(capture_degraded_notice(
                        id,
                        CHANGED,
                        Some(CaptureCause::SourceChanged),
                    ));
                }
            }
        }
        notices
    }
}
