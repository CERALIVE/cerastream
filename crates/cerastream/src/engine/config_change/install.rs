//! What a proven change makes current: for the graph that replaced the old one, and for the
//! one that stayed and only has another size.

use super::recovery::Route;
use super::*;
use crate::engine::change_policy::KnownGoodTarget;
use crate::engine::intent::{copy_live_controls, LiveSnapshot};
use crate::engine::mic_routes::BoundAudio;
use crate::engine::session::resolve_overrides;

pub(super) struct Proven<'a> {
    pub(super) attempt: &'a str,
    pub(super) applied: Terminal,
    /// What the operator had when the graph began to prove itself.
    pub(super) before: Option<LiveSnapshot>,
    pub(super) intended: StartParams,
    pub(super) projection: StartParams,
    pub(super) binding: Option<Arc<BoundAudio>>,
    pub(super) route: Option<&'a Route>,
}

impl Engine {
    /// `None` once the settings are current. A verdict that was already final stands.
    pub(super) fn install_change(
        &self,
        inner: &mut Inner,
        proven: Proven<'_>,
    ) -> Option<ChangeConfigResult> {
        let Proven {
            attempt,
            applied,
            before,
            mut intended,
            mut projection,
            binding,
            route,
        } = proven;
        let geometry = resolve_overrides(&projection);
        // The irrevocable point: only infallible swaps follow it.
        if let Err(decided) = inner.stop_ledger.change.reserve_install(attempt, applied) {
            return Some(self.finish_change(inner, attempt, decided));
        }
        // What the operator changed on the candidate while it was proving itself.
        inner.intent.carry_live(before.as_ref(), &mut intended);
        copy_live_controls(&intended, &mut projection);
        let mut target = KnownGoodTarget {
            mode_owner: inner.session.as_ref().and_then(Session::preset_owner),
            params: projection.clone(),
            input_identity: None,
            bound_audio: binding,
        };
        if let Some(session) = inner.session.as_ref() {
            target.witness(session);
        }
        target.input_identity = inner
            .rebuild_cameras
            .iter()
            .find(|d| Some(&d.id) == target.params.input_id.as_ref())
            .and_then(usb_identity_of)
            .or(target.input_identity);
        self.known_good.lock().confirm(target);
        inner.intent.trial = None;
        inner.intent.unconfirmed = false;
        if let Ok(mut geometry) = geometry {
            geometry.resolution = intended.resolution.as_ref().and(geometry.resolution);
            let preview = self.preview_leg.capture_geometry();
            preview.apply(&geometry, &intended);
        }
        let policy = intended.failover_rate_policy.unwrap_or_default();
        inner.failover_rate_policy = policy;
        if let Some(session) = inner.session.as_mut() {
            session.failover_rate_policy = policy;
        }
        if let Some(running) = inner.current_params.as_mut() {
            running.failover_rate_policy = intended.failover_rate_policy;
        }
        if let Some(route) = route {
            route.settle(inner, Some((intended, &projection)));
            inner.restore_cover_home(route);
        } else {
            inner.settle_change(intended, &projection, self.now_ms());
        }

        inner.report_suspension();
        inner.settle_claimed();
        self.announce_owed_locked(inner);
        None
    }

    /// Save what [`Self::install_change`] made current, then reply.
    pub(super) async fn finish_applied(
        &self,
        attempt: &str,
        applied: Terminal,
    ) -> ChangeConfigResult {
        let preview = self.preview_leg.capture_geometry();
        if let Err(error) = tokio::task::spawn_blocking(move || preview.persist()).await {
            cerastream_core::jlog!(Error, "preview persistence worker: {error}");
        }
        self.finish_change(&mut self.inner.lock(), attempt, applied)
    }
}
