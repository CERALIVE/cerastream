use std::collections::BTreeMap;

use cerastream_core::sources::{DiscoveredDevice, InputKind};
use cerastream_hal::HardwareKind;
use cerastream_ipc::{error::CaptureCause, events::Event};

use super::{CaptureRebindCtx, Session};
use crate::engine::capture::hdmirx::node::SourceChanges;
use crate::engine::capture_resilience::{capture_degraded_notice, OwnedCaptureLegBuild};

impl CaptureRebindCtx {
    pub(crate) fn watch_sources<'a>(
        routes: impl Iterator<Item = (&'a DiscoveredDevice, &'a OwnedCaptureLegBuild)>,
    ) -> BTreeMap<String, SourceChanges> {
        routes
            .filter_map(|(device, recipe)| {
                let build = recipe.leg_build();
                if build.platform != HardwareKind::Rk3588 {
                    return None;
                }
                let InputKind::HdmiV4l2 { device: path } =
                    crate::engine::held_devices::leg_input_kind(&build, device).ok()?
                else {
                    return None;
                };
                match SourceChanges::subscribe(&path) {
                    Ok(watch) => Some((device.id.clone(), watch)),
                    Err(error) => {
                        eprintln!(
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

impl Session {
    pub(super) fn reconcile_source_changes(&mut self) -> Vec<Event> {
        let mut changed = Vec::new();
        if let Some(ctx) = self.rebind.as_mut() {
            ctx.source_changes
                .retain(|id, watch| match watch.take_changed() {
                    Ok(pending) => {
                        if pending {
                            changed.push(id.clone());
                        }
                        true
                    }
                    Err(error) => {
                        eprintln!("HDMI source-change watch retired: device={id} error={error}");
                        false
                    }
                });
        }
        self.apply_source_changes(&changed)
    }

    pub(super) fn source_change_before_bus_error(&mut self, id: &str) -> Option<Event> {
        let changed = self
            .rebind
            .as_ref()
            .and_then(|ctx| ctx.source_changes.get(id))
            .is_some_and(|watch| watch.take_changed().unwrap_or(false));
        if changed {
            self.apply_source_changes(&[id.to_string()]).pop()
        } else {
            None
        }
    }

    pub(crate) fn apply_source_changes(&mut self, changed: &[String]) -> Vec<Event> {
        let mut notices = Vec::new();
        for id in changed {
            let owned = self
                .rebind
                .as_ref()
                .is_some_and(|ctx| ctx.builds.contains_key(id));
            if !owned {
                continue;
            }
            self.degrade_capture_leg(id);
            if let Some(ctx) = self.rebind.as_mut() {
                // A new signal is a new recovery episode, not another retry of the old signal.
                ctx.attempts.remove(id);
                ctx.capture_causes
                    .insert(id.clone(), CaptureCause::SourceChanged);
            }
            notices.push(capture_degraded_notice(
                id,
                "HDMI source changed; renegotiating capture",
                Some(CaptureCause::SourceChanged),
            ));
        }
        notices
    }
}
