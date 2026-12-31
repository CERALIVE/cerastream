//! Operator intent, separated from the running projection (Todo 10).
//!
//! Every prior transaction (`start`, `change-config`) conflated two things that
//! this todo pulls apart: what the OPERATOR asked for, and what is actually
//! RUNNING right now. They agree almost all the time — which is exactly why the
//! distinction was invisible until an INTERNAL transition (todo 7's standby leg,
//! and the safe-harbor path this file's sibling `internal_transition.rs` adds)
//! needed to run the session through a temporarily reduced projection without
//! forgetting what the operator actually configured.
//!
//! [`IntentState`] lives on `Inner`:
//!
//! - **Operator transactions** (`start`/`stop`/`change-config`/`switch-input`,
//!   driven from `lifecycle.rs` and `config_change.rs`) write [`Self::intended`]
//!   separately from the active camera. Ordinary edits preserve recovery;
//!   an accepted camera pick replaces the automatic return.
//! - **The internal transition executor** (`internal_transition.rs`) writes
//!   [`Self::pending`] (via [`Engine::request_internal_transition`]) and, on a
//!   terminal outcome, [`Self::suspension`] — it NEVER touches [`Self::intended`].
//! - **Acknowledged live writes** update only the applied controls in both
//!   projections and advance their field's write order.
//!
//! [`Self::intended`] is therefore always "what the operator would see running if
//! nothing were suspended", and [`Self::suspension`] (when `Some`) is the honest
//! record of why the RUNNING session currently differs from that.

use cerastream_core::graph::{config_mapping, Resolution};
use cerastream_ipc::events::{CaptureSuspension, SuspensionKind, TransitionKind};
use cerastream_ipc::messages::StartParams;
use std::sync::Arc;

use super::{mic_routes::BoundAudio, Inner};

impl Inner {
    pub(super) fn remember_trial(&mut self) {
        self.intent.trial.clone_from(&self.current_params);
        self.intent.unconfirmed = true;
        self.intent.projection_diverged = true;
    }

    /// Loss follows the graph on air. A trial is never the base for an operator edit.
    pub(super) fn recovery_params(&self) -> Option<&StartParams> {
        if self.intent.unconfirmed {
            self.intent.trial.as_ref().or(self.current_params.as_ref())
        } else {
            self.intent.intended.as_ref()
        }
    }

    /// A gated backup (or the black picture covering its restore) owns the
    /// current camera parameters and pixels. Intent still owns the return.
    pub(super) fn adapted_backup(&self) -> Option<&StartParams> {
        let suspension = self.intent.suspension?;
        if suspension.suspension_kind != SuspensionKind::RateAdapted {
            return None;
        }
        self.current_params.as_ref()
    }

    pub(super) fn covering_layout(&self) -> bool {
        !self.intent.unconfirmed
            && self.intent.projection_kind() == Some(TransitionKind::Suspend)
            && self
                .intent
                .intended
                .as_ref()
                .is_some_and(|p| p.composition.is_some())
    }

    /// A replacement session starts without any suspension metadata.
    /// Report the transaction that survives the outcome gate, not its candidate.
    pub(super) fn report_suspension(&mut self) {
        // A cut can change which role is missing without rebuilding the graph.
        // Keep the pair, its dwell and any queued return intact.
        if self.covering_layout() {
            if let Some(session) = &self.session {
                let since = self.intent.suspension.map_or_else(
                    || session.origin.elapsed().as_millis() as u64,
                    |s| s.since_ms,
                );
                self.settle_suspension(Some(TransitionKind::Suspend), since);
            }
        }
        if let Some(session) = self.session.as_mut() {
            session.capture_suspension = self
                .intent
                .suspension
                .map(|s| s.on_wire(self.intent.resume_attempts));
            // A direct rollback to the same main-only picture keeps the wait
            // but builds a new capture record. Preserve any actual probe error.
            let inset = self
                .intent
                .trial
                .as_ref()
                .filter(|_| self.intent.unconfirmed)
                .or(self.intent.intended.as_ref())
                .filter(|_| self.intent.waiting_for_inset)
                .and_then(|p| p.composition.as_ref())
                .map(|layout| &layout.secondary_input_id)
                .filter(|id| session.cameras.is_lost(id));
            if let (Some(ctx), Some(id)) = (&mut session.rebind, inset) {
                ctx.capture_causes
                    .entry(id.clone())
                    .or_insert(cerastream_ipc::error::CaptureCause::SecondaryUnavailable);
            }
        }
    }

    fn settle_suspension(&mut self, kind: Option<TransitionKind>, since_ms: u64) {
        let before = self.intent.suspension;
        let intended = self.recovery_params();
        // A main-only graph still owes the layout even when the inset
        // has opened. Only a lost input belongs in the degraded list.
        let waiting = kind == Some(TransitionKind::Suspend)
            && intended.is_some_and(|params| self.serving_layout_main(params).is_some());
        let next = kind
            .filter(|_| !waiting)
            .and_then(|kind| suspension_after_success(kind, since_ms, intended));
        self.intent.waiting_for_inset = waiting;
        // Black standby covers for whatever the stream stood in for.
        let harbor = |own: &Suspension| own.kind == TransitionKind::SafeHarbor;
        self.intent.suspension = next.map(|own| Suspension {
            suspension_kind: before
                .filter(|_| harbor(&own))
                .map_or(own.suspension_kind, |before| before.suspension_kind),
            ..own
        });
    }

    /// Accept the running graph and its camera places.
    pub(super) fn settle_deviation(&mut self, kind: Option<TransitionKind>, since_ms: u64) {
        if matches!(kind, Some(TransitionKind::Resume | TransitionKind::Restore)) {
            self.intent.resume_attempts = 0;
            self.intent.refusal = None;
        }
        self.settle_suspension(kind, since_ms);
        let layout = self
            .intent
            .trial
            .as_ref()
            .filter(|_| self.intent.unconfirmed)
            .or(self.intent.intended.as_ref())
            .and_then(|own| {
                let inset = &own.composition.as_ref()?.secondary_input_id;
                Some([own.input_id.as_deref()?, inset])
            });
        if let Some(session) = self.session.as_mut() {
            if let Some(picks) = layout {
                session.cameras.set_picks(&picks);
            }
            if self.intent.suspension.is_none() {
                session.cameras.forget_picked_name();
            }
        }
        if self.intent.suspension.is_none() {
            self.rate_adapt_restore_pending = false;
            self.rate_adapt_projection = None;
            self.rate_adapt_dwell = None;
        }
    }

    /// Record a live write in both projections. Call only at the actuator's
    /// commit point, never with fields copied from an RPC's echoed reply.
    pub(super) fn remember_live_params(
        &mut self,
        field: LiveField,
        mut write: impl FnMut(&mut StartParams),
    ) {
        for params in [
            &mut self.current_params,
            &mut self.intent.intended,
            &mut self.intent.trial,
        ]
        .into_iter()
        .flatten()
        {
            write(params);
        }
        self.intent.live_order.note(field);
    }
}

#[derive(Clone, Copy)]
pub(super) enum LiveField {
    Bitrate,
    Audio,
    Policy,
}

#[derive(Debug, Clone, Copy, Default)]
struct LiveOrder {
    bitrate: u64,
    audio: u64,
    policy: u64,
}

impl LiveOrder {
    fn note(&mut self, field: LiveField) {
        let revision = match field {
            LiveField::Bitrate => &mut self.bitrate,
            LiveField::Audio => &mut self.audio,
            LiveField::Policy => &mut self.policy,
        };
        *revision = revision.wrapping_add(1);
    }
}

pub(super) struct LiveSnapshot {
    params: StartParams,
    order: LiveOrder,
    camera_order: u64,
}

/// A capture-loss internal transition still queued for execution. Storing a new
/// request OVERWRITES any not-yet-executed prior one — latest-wins, because only
/// the most recent projection reflects the operator's current
/// [`IntentState::intended`] plus the most recent loss/recovery signal.
#[derive(Debug, Clone)]
pub(crate) struct InternalRequest {
    pub(crate) kind: TransitionKind,
    pub(crate) projection: StartParams,
    pub(crate) generation: u64,
    backup_recovery: bool,
    pub(super) trigger: Option<super::internal_transition::Trigger>,
    pub(super) restore_input_id: Option<String>,
}

impl InternalRequest {
    pub(super) fn is_quality_adaptation(&self) -> bool {
        self.kind == TransitionKind::Adapt && !self.backup_recovery
    }
}

/// Why the RUNNING session currently deviates from [`IntentState::intended`].
/// Transition phase and operator-visible suspension cause are distinct vocabularies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Suspension {
    pub(crate) kind: TransitionKind,
    pub(crate) suspension_kind: SuspensionKind,
    pub(crate) since_ms: u64,
}

impl Suspension {
    pub(crate) const fn on_wire(self, resume_attempts: u32) -> CaptureSuspension {
        CaptureSuspension {
            kind: self.suspension_kind,
            since_ms: self.since_ms,
            resume_attempts,
        }
    }
}

/// Operator intent vs. the running projection, plus the one internal-transition
/// request slot every internal transaction is driven from.
#[derive(Debug, Default)]
pub(crate) struct IntentState {
    live_order: LiveOrder,
    /// A repeated manual pick is still a new decision, even on the same id.
    pub(super) camera_order: u64,
    pub(super) route_reserved: bool,
    /// What the operator most recently asked for, via `start` or `change-config`.
    /// `None` only before the first `start` of this process. NEVER written by an
    /// internal transition.
    pub(crate) intended: Option<StartParams>,
    /// Current verified capture bindings stay with intent across internal rebuilds.
    pub(super) bound_audio: Option<Arc<BoundAudio>>,
    /// The operator-visible suspension, when the reduced graph has a wire reason.
    pub(crate) suspension: Option<Suspension>,
    /// The main is on air while the inset is missing or settling.
    pub(super) waiting_for_inset: bool,
    /// The latest not-yet-executed internal-transition request. Latest-wins:
    /// [`Self::set_pending`] silently replaces whatever was queued.
    pub(crate) pending: Option<InternalRequest>,
    /// Failed returns in this recovery episode.
    pub(crate) resume_attempts: u32,
    /// Why the last automatic change was refused.
    pub(super) refusal: Option<String>,
    /// The operator cleared the suspension with a new command, but its
    /// accepted running projection still differs from `intended`. Keep future
    /// deltas based on intent until a build actually restores that projection.
    pub(crate) projection_diverged: bool,
    /// The factual graph is a live trial, never an implicit base for another edit.
    pub(super) unconfirmed: bool,
    /// The trial's full route survives a temporary single-camera projection.
    pub(super) trial: Option<StartParams>,
}

impl IntentState {
    pub(super) fn projection_kind(&self) -> Option<TransitionKind> {
        self.suspension
            .map(|s| s.kind)
            .or(self.waiting_for_inset.then_some(TransitionKind::Suspend))
    }

    /// A fresh Start cannot inherit the previous session's suspension or writes.
    pub(crate) fn on_operator_start(&mut self, params: StartParams) {
        self.intended = Some(params);
        self.live_order = LiveOrder::default();
        self.bound_audio = None;
        self.clear_transaction();
        self.projection_diverged = false;
        self.unconfirmed = false;
    }

    /// Stop or a new routing decision supersedes the queued transition.
    /// `intended` is left
    /// alone here — `stop` does not erase what the operator asked for, it just
    /// means nothing is running right now to deviate from it.
    pub(crate) fn clear_transaction(&mut self) {
        self.trial = None;
        self.resume_attempts = 0;
        self.refusal = None;
        self.pending = None;
        self.suspension = None;
        self.waiting_for_inset = false;
    }

    /// Clear the old routing decision. After a switch within a waiting
    /// pair, the caller restores the layout in its new order.
    pub(crate) fn on_switch_input(&mut self, input_id: &str) {
        self.camera_order = self.camera_order.wrapping_add(1);
        self.clear_transaction();
        if let Some(intended) = self.intended.as_mut() {
            // The camera-bound preset is resolved by identity at graph build.
            if intended.orientation_owner.is_some()
                && intended.input_id.as_deref() != Some(input_id)
            {
                intended.input_mode = None;
            }
            intended.input_id = Some(input_id.to_string());
            intended.composition = None;
            self.projection_diverged = true;
        }
    }

    /// The base a `change-config` delta merges onto: `intended` when one exists
    /// (the normal case, and the only case that matters during a suspension —
    /// merging onto the RUNNING params would bake the suspended projection's
    /// narrowed fields into the operator's next intent), falling back to
    /// `fallback` (the running params) only before any `intended` has ever been
    /// recorded.
    #[must_use]
    pub(crate) fn merge_base(&self, fallback: &StartParams) -> StartParams {
        if self.projection_kind().is_some() || self.projection_diverged || self.unconfirmed {
            self.intended.clone().unwrap_or_else(|| fallback.clone())
        } else {
            fallback.clone()
        }
    }

    /// Record `merged` as the new intent and clear the transaction — every
    /// operator `change-config` call, successful or not, is a fresh instruction.
    pub(crate) fn set_intended(&mut self, merged: StartParams, applied: &StartParams) {
        self.clear_transaction();
        self.projection_diverged = merged != *applied;
        self.intended = Some(merged);
    }

    pub(super) fn live_snapshot(&self) -> Option<LiveSnapshot> {
        Some(LiveSnapshot {
            params: self.intended.clone()?,
            order: self.live_order,
            camera_order: self.camera_order,
        })
    }

    /// Carry writes newer than the snapshot, even if they reaffirmed its value.
    pub(super) fn carry_live(&self, before: Option<&LiveSnapshot>, next: &mut StartParams) {
        let Some((before, live)) = before.zip(self.intended.as_ref()) else {
            return;
        };
        if self.live_order.bitrate != before.order.bitrate {
            next.bitrate.clone_from(&live.bitrate);
        }
        if self.live_order.policy != before.order.policy {
            next.failover_rate_policy = live.failover_rate_policy;
        }
        if self.live_order.audio != before.order.audio {
            next.audio = live.audio.clone();
        }
        if self.camera_order != before.camera_order || live.composition != before.params.composition
        {
            next.input_id = live.input_id.clone();
            next.composition = live.composition.clone();
        } else if live.input_id != before.params.input_id && next.input_id == before.params.input_id
        {
            // A renumber follows the old camera, not a new pick in this Apply.
            next.input_id.clone_from(&live.input_id);
        }
    }

    /// Latest-wins internal-transition request.
    pub(crate) fn set_pending(
        &mut self,
        kind: TransitionKind,
        projection: StartParams,
        generation: u64,
    ) -> &mut InternalRequest {
        self.pending.insert(InternalRequest {
            kind,
            projection,
            generation,
            backup_recovery: false,
            trigger: None,
            restore_input_id: None,
        })
    }

    /// Restore camera delivery from safe harbor, not an optional quality change.
    pub(super) fn set_pending_backup_recovery(&mut self, projection: StartParams, generation: u64) {
        self.pending = Some(InternalRequest {
            kind: TransitionKind::Adapt,
            projection,
            generation,
            backup_recovery: true,
            trigger: Some(super::internal_transition::Trigger::Harbor(
                SuspensionKind::RateAdapted,
            )),
            restore_input_id: None,
        });
    }

    pub(super) fn set_pending_rate_restore(
        &mut self,
        projection: StartParams,
        generation: u64,
        input_id: String,
        since: std::time::Instant,
    ) {
        self.pending = Some(InternalRequest {
            kind: TransitionKind::Restore,
            projection,
            generation,
            backup_recovery: false,
            trigger: Some(super::internal_transition::Trigger::Return(since, None)),
            restore_input_id: Some(input_id),
        });
    }

    /// Take the queued request, if any — the supervision tick's admission read.
    pub(crate) fn take_pending(&mut self) -> Option<InternalRequest> {
        self.pending.take()
    }
}

/// Carry applied tuning across a graph replacement without changing the graph's
/// proven capture or audio bindings. Mix settings follow the logical leg ID.
pub(super) fn copy_live_controls(from: &StartParams, to: &mut StartParams) {
    to.bitrate.min_bitrate = from.bitrate.min_bitrate;
    to.bitrate.max_bitrate = from.bitrate.max_bitrate;
    to.failover_rate_policy = from.failover_rate_policy;
    let Some(audio) = from.audio.as_ref() else {
        return;
    };
    if let Some(delay) = audio.delay_ms {
        to.audio.get_or_insert_with(Default::default).delay_ms = Some(delay);
    }
    let Some((from, to)) = audio
        .inputs
        .as_ref()
        .zip(to.audio.as_mut().and_then(|audio| audio.inputs.as_mut()))
    else {
        return;
    };
    for leg in to {
        if let Some(live) = from.iter().find(|live| live.input_id == leg.input_id) {
            leg.gain_db = live.gain_db;
            leg.mute = live.mute;
            leg.delay_ms = live.delay_ms;
        }
    }
}

#[must_use]
pub(crate) fn project(
    intended: &StartParams,
    suspension: Option<TransitionKind>,
    source_default: Option<Resolution>,
) -> StartParams {
    match suspension {
        None | Some(TransitionKind::Resume | TransitionKind::Restore) => intended.clone(),
        Some(TransitionKind::SafeHarbor) => standby_only_projection(intended, source_default),
        Some(TransitionKind::Suspend) => {
            let mut projection = intended.clone();
            projection.composition = None;
            projection.video_passthrough = Some(cerastream_ipc::messages::VideoPassthrough::Off);
            projection
        }
        Some(TransitionKind::Adapt) => intended.clone(),
    }
}

/// The safe-harbor projection: `intended`'s encode/transport params verbatim,
/// with every capture requirement stripped so the build attempts NO capture leg
/// at all, and the standby leg forced active. Reusing the ordinary
/// `input_id = STANDBY_LEG_ID` admission path (rather than inventing a new one)
/// is what makes this "a transcode switching session with no capture
/// requirement" — the test-pattern pipeline id keeps `capture_intent_from_pipeline`
/// from ever attempting a real device, and `plan_initial_active` resolves an
/// explicit, present `input_id` straight to that leg.
///
/// `source_default` is the resolution `intended` encodes when it carries none.
/// The test pattern has no default of its own, so the projection pins it and the
/// standby keeps the stream's size; pinning opens no camera, as nothing here does.
#[must_use]
pub(crate) fn standby_only_projection(
    intended: &StartParams,
    source_default: Option<Resolution>,
) -> StartParams {
    let mut projection = intended.clone();
    projection.pipeline = super::hardware::TEST_PATTERN_ALIASES[2].to_string();
    projection.input_id = Some(super::STANDBY_LEG_ID.to_string());
    projection.composition = None;
    projection.input_mode = None;
    projection.resolution = intended
        .resolution
        .clone()
        .or_else(|| source_default.map(config_mapping::resolution_to_wire));
    projection
}

/// Whether `kind`'s SUCCESS leaves the session suspended (`Suspend`/`Adapt`,
/// and the safe-harbor fallback) or restored (`Resume`/`Restore`). A resume-class
/// kind that succeeds clears [`IntentState::suspension`] outright rather than
/// recording itself as a new suspension — the whole point of running it.
#[must_use]
pub(crate) fn suspension_after_success(
    kind: TransitionKind,
    since_ms: u64,
    intended: Option<&StartParams>,
) -> Option<Suspension> {
    match kind {
        TransitionKind::Resume | TransitionKind::Restore => None,
        TransitionKind::Suspend | TransitionKind::Adapt | TransitionKind::SafeHarbor => {
            let suspension_kind = if kind == TransitionKind::Adapt {
                SuspensionKind::RateAdapted
            } else if intended.is_some_and(|p| p.composition.is_some()) {
                SuspensionKind::CompositionPrimaryAbsent
            } else if intended.is_some_and(|p| {
                p.video_passthrough
                    .is_none_or(|mode| mode != cerastream_ipc::messages::VideoPassthrough::Off)
            }) {
                SuspensionKind::PassthroughSourceAbsent
            } else {
                SuspensionKind::RateAdapted
            };
            Some(Suspension {
                kind,
                suspension_kind,
                since_ms,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pipeline: &str) -> StartParams {
        let mut base: StartParams = serde_json::from_value(serde_json::json!({
            "pipeline": pipeline,
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000},
        }))
        .expect("valid StartParams fixture");
        base.composition = None;
        base
    }

    #[test]
    fn operator_start_resets_every_internal_transition_field() {
        let mut intent = IntentState::default();
        intent.set_pending(TransitionKind::Suspend, params("hdmi"), 0);
        intent.suspension = Some(Suspension {
            kind: TransitionKind::Suspend,
            suspension_kind: SuspensionKind::RateAdapted,
            since_ms: 10,
        });
        intent.resume_attempts = 3;

        intent.on_operator_start(params("hdmi"));

        assert!(intent.pending.is_none());
        assert!(intent.suspension.is_none());
        assert_eq!(intent.resume_attempts, 0);
        assert_eq!(
            intent.intended.as_ref().map(|p| p.pipeline.clone()),
            Some("hdmi".to_string())
        );
    }

    #[test]
    fn switch_input_rewrites_intended_and_drops_composition() {
        let mut intent = IntentState::default();
        let mut started = params("hdmi");
        started.composition = serde_json::from_value(serde_json::json!({
            "secondary_input_id": "camera-b", "layout": "pip-top-right"
        }))
        .unwrap();
        intent.on_operator_start(started);
        intent.set_pending(TransitionKind::Suspend, params("hdmi"), 0);
        intent.suspension = Some(Suspension {
            kind: TransitionKind::Suspend,
            suspension_kind: SuspensionKind::RateAdapted,
            since_ms: 5,
        });

        intent.on_switch_input("video1");

        assert!(intent.pending.is_none());
        assert!(intent.suspension.is_none());
        let intended = intent.intended.expect("intended survives");
        assert_eq!(intended.input_id.as_deref(), Some("video1"));
        assert!(intended.composition.is_none());
    }

    #[test]
    fn merge_base_prefers_intended_over_the_running_params() {
        let mut intent = IntentState::default();
        intent.on_operator_start(params("hdmi"));
        intent.suspension = Some(Suspension {
            kind: TransitionKind::Suspend,
            suspension_kind: SuspensionKind::RateAdapted,
            since_ms: 1,
        });
        let running = params("standby-projection");
        assert_eq!(intent.merge_base(&running).pipeline, "hdmi");

        intent.suspension = None;
        assert_eq!(intent.merge_base(&running).pipeline, "standby-projection");
        let empty = IntentState::default();
        assert_eq!(empty.merge_base(&running).pipeline, "standby-projection");
    }

    #[test]
    fn standby_only_projection_strips_capture_and_targets_the_standby_leg() {
        let mut intended = params("hdmi");
        intended.input_id = Some("video0".to_string());
        intended.resolution = Some("1920x1080".to_string());

        let projection = standby_only_projection(&intended, None);

        assert_eq!(projection.pipeline, "test_pattern");
        assert_eq!(
            projection.input_id.as_deref(),
            Some(super::super::STANDBY_LEG_ID)
        );
        assert!(projection.composition.is_none());
        assert_eq!(
            projection.resolution, intended.resolution,
            "encode params are carried verbatim"
        );
        assert_eq!(projection.bitrate, intended.bitrate);
        assert_eq!(projection.srt.host, intended.srt.host);
    }

    #[test]
    fn resume_class_kinds_clear_suspension_on_success() {
        assert_eq!(
            suspension_after_success(TransitionKind::Resume, 1, None),
            None
        );
        assert_eq!(
            suspension_after_success(TransitionKind::Restore, 1, None),
            None
        );
    }

    #[test]
    fn suspend_class_kinds_record_themselves_on_success() {
        assert_eq!(
            suspension_after_success(TransitionKind::Suspend, 7, None),
            Some(Suspension {
                kind: TransitionKind::Suspend,
                suspension_kind: SuspensionKind::RateAdapted,
                since_ms: 7
            })
        );
        assert_eq!(
            suspension_after_success(TransitionKind::SafeHarbor, 9, None),
            Some(Suspension {
                kind: TransitionKind::SafeHarbor,
                suspension_kind: SuspensionKind::RateAdapted,
                since_ms: 9
            })
        );
        assert_eq!(
            suspension_after_success(TransitionKind::Adapt, 3, None),
            Some(Suspension {
                kind: TransitionKind::Adapt,
                suspension_kind: SuspensionKind::RateAdapted,
                since_ms: 3
            })
        );
    }
}
