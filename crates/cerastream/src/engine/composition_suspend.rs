//! Composition suspend/resume. A main camera that is lost is covered in the graph that is on air if the
//! compositor can draw the inset alone (`capture_rebind/cover.rs`). This module then only decides when it is
//! back for good. Everything else that ends a layout latches `CompositionSession::mark_down`: an older
//! compositor, an error of the compositor itself, an inset that does not send. No picture goes out for that
//! long. After a grace period the session is suspended to the secondary alone, as an ordinary single-source
//! stream, and picture-in-picture resumes once the primary has rejoined that session and been stable. With
//! neither camera left there is no grace period.
//!
//! That rides the internal-transition primitive (`Engine::request_internal_transition`) end to end: evaluated
//! every tick, entirely under one `inner` lock, NEVER acquiring `Engine.lifecycle` — the actual transaction
//! executes later, on `internal_transition_tick`'s own spawned task. The grace clock is
//! `CompositionSession::down_since`. An earlier black floor in front of `sink_0` was never tested on a board and
//! was removed (`docs/notes/capture-leg-resilience.md` §11).
//!
//! The composition primary is the named input or the first retained
//! layout place for an automatic choice. Only the resume projection
//! needs a concrete name. Once the projection has rebuilt into an ordinary
//! switching session, the primary starts out as one of its lost cameras
//! (`Engine::split_lost`), even when discovery lists it again already: only an
//! ordinary rejoin opens it. That moves `intended` to the ID the camera returns
//! under, and its `CaptureRebindCtx.committed_at` entry is this module's only
//! "has it proven itself" signal — the SAME clock the ordinary re-promotion
//! dwell reads.

use std::time::{Duration, Instant};

use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{Event, TransitionKind};
use cerastream_ipc::messages::StartParams;

use super::authority::CutIn;
use super::capture_rebind::CameraEdits;
use super::composition::Cover;
use super::{Engine, Inner, SessionMode};

/// The grace period a composition primary may sit down
/// (`CompositionSession::down_since`) before the session suspends to the
/// secondary alone.
pub(super) const COMPOSITION_SUSPEND_GRACE_MS: u64 = 2_000;

/// How long the composition primary must be committed and stable, as an
/// ordinary leg of the suspended session, before a resume is attempted.
/// Reuses todo 5's re-promotion dwell (`REPROMOTE_DWELL_MS`) — the same "has
/// this leg proven itself" bar every other automatic re-promotion uses.
pub(super) const RESUME_STABLE_DWELL_MS: u64 =
    super::capture_resilience::recovery_lanes::REPROMOTE_DWELL_MS;

/// After this many failures, require a longer stable interval between rebuilds.
pub(super) const MAX_RESUME_ATTEMPTS: u32 = 3;

/// What one tick should request about a composition's suspend/resume state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspendDecision {
    /// Grace expired: request `Suspend` toward the secondary.
    SuspendToSecondary,
    /// The primary is committed and stable in the suspended session: request
    /// `Resume` back to the full composition.
    Resume,
}

/// The state one tick needs to decide, snapshotted under `inner` so the pure
/// planner below never touches a lock or a live `Session` itself.
struct SuspendSnapshot {
    /// The operator's own intent still names a composition — the scope gate
    /// every branch shares. `false` once an operator switch-input or a
    /// composition-dropping change-config has run (todo 10's existing rule).
    composition_intended: bool,
    in_composition_mode: bool,
    /// The layout goes on without its main camera in its own graph, or did.
    covers: bool,
    down_since: Option<Instant>,
    /// No camera is open any more, in a layout that would go on with one.
    both_lost: bool,
    suspension_kind: Option<TransitionKind>,
    resume_attempts: u32,
    primary_committed_at: Option<Instant>,
    session_present: bool,
    pending_present: bool,
    change_in_flight: bool,
}

/// The steady-state decision: suspend on an expired grace, or resume on a
/// proven-stable primary. Never mutates anything — [`composition_suspend_tick_locked`]
/// is the sole writer.
fn plan_composition_suspend(snapshot: &SuspendSnapshot, now: Instant) -> Option<SuspendDecision> {
    if !snapshot.composition_intended
        || snapshot.pending_present
        || snapshot.change_in_flight
        || !snapshot.session_present
    {
        return None;
    }
    if let Some(since) = snapshot.down_since {
        let elapsed = now.saturating_duration_since(since);
        return (snapshot.both_lost
            || elapsed >= Duration::from_millis(COMPOSITION_SUSPEND_GRACE_MS))
        .then_some(SuspendDecision::SuspendToSecondary);
    }
    if snapshot.in_composition_mode && !snapshot.covers {
        return None;
    }
    if snapshot.suspension_kind != Some(TransitionKind::Suspend) {
        return None;
    }
    let committed = snapshot.primary_committed_at?;
    let elapsed = now.saturating_duration_since(committed);
    let dwell = if snapshot.resume_attempts >= MAX_RESUME_ATTEMPTS {
        Duration::from_secs(30)
    } else {
        Duration::from_millis(RESUME_STABLE_DWELL_MS)
    };
    (elapsed >= dwell).then_some(SuspendDecision::Resume)
}

/// Whether the session just fell to the generic internal-transition safe
/// harbor while a composition suspend/resume episode was in progress — the
/// signal a Resume attempt failed and the running session dropped all the way
/// to standby. Split from [`plan_composition_suspend`] because acting on it
/// WRITES `resume_attempts` (a side effect the steady-state planner must stay
/// free of) and its notify decision depends on the value AFTER incrementing.
fn failed_resume_recovery(snapshot: &SuspendSnapshot) -> bool {
    snapshot.composition_intended
        && !snapshot.pending_present
        && !snapshot.change_in_flight
        && snapshot.session_present
        && snapshot.suspension_kind == Some(TransitionKind::SafeHarbor)
}

/// The secondary-only projection: `intended` verbatim, with composition
/// stripped and the secondary named as the explicit target. `None` only if
/// `intended` carries no composition config — every caller already gates on
/// [`SuspendSnapshot::composition_intended`], so this stays honest rather than
/// panicking on a state that should be unreachable.
pub(super) fn suspend_to_secondary_projection(intended: &StartParams) -> Option<StartParams> {
    let composition = intended.composition.as_ref()?;
    let mut projection = intended.clone();
    projection.input_id = Some(composition.secondary_input_id.clone());
    projection.composition = None;
    Some(projection)
}

fn max_resume_attempts_notice(output: &str) -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some(format!("composition resume failed; streaming {output}")),
        selected: false,
        capture_cause: None,
    }
}

impl Engine {
    /// Supervision-loop tick: evaluate the live session's composition
    /// suspend/resume state and, if warranted, queue an internal-transition
    /// request. Never executes the transaction itself — that is
    /// `internal_transition_tick`'s job, on its own spawned task — and never
    /// takes `Engine.lifecycle`.
    pub(crate) fn composition_suspend_tick(&self) {
        let mut inner = self.inner.lock();
        // Measure the dwell on the same clock that recorded the camera commits.
        let now = inner
            .session
            .as_ref()
            .and_then(|s| s.rebind.as_ref())
            .map_or_else(Instant::now, |ctx| ctx.now());
        let mut edits = CameraEdits::held_by(Some(&self.kept_capture));
        let notice = composition_suspend_tick_locked(&mut inner, now, &mut edits);
        drop(inner);
        edits.run(Some(&self.kept_capture), Some((&self.inner, CutIn::Camera)));
        if let Some(notice) = notice {
            self.publish(notice);
        }
    }
}

#[cfg(test)]
pub(super) fn composition_suspend_tick_at(inner: &mut Inner, now: Instant) -> Option<Event> {
    let mut edits = CameraEdits::default();
    let notice = composition_suspend_tick_locked(inner, now, &mut edits);
    edits.run(None, None);
    notice
}

/// The lock-held half of the tick, split out so the decision logic is
/// reachable directly against a fake `Inner` in tests without a full `Engine`.
fn composition_suspend_tick_locked(
    inner: &mut Inner,
    now: Instant,
    edits: &mut CameraEdits,
) -> Option<Event> {
    inner.settle_cover();
    let snapshot = build_snapshot(inner);

    if failed_resume_recovery(&snapshot) {
        let notice = inner.note_layout_failure();
        request_suspend_to_secondary(inner);
        return notice;
    }

    match plan_composition_suspend(&snapshot, now) {
        Some(SuspendDecision::SuspendToSecondary) => request_suspend_to_secondary(inner),
        Some(SuspendDecision::Resume) => {
            if inner.uncover(edits) {
                return None;
            }
            if let Some(mut projection) = inner.recovery_params().cloned() {
                projection.input_id = inner.layout_main(&projection).map(str::to_owned);
                Engine::request_internal_transition(inner, TransitionKind::Resume, projection);
            }
        }
        None => {}
    }
    None
}

fn request_suspend_to_secondary(inner: &mut Inner) {
    let Some(intended) = inner.recovery_params() else {
        return;
    };
    let Some(projection) = suspend_to_secondary_projection(intended) else {
        return;
    };
    Engine::request_internal_transition(inner, TransitionKind::Suspend, projection);
}

impl Inner {
    pub(super) fn note_layout_failure(&mut self) -> Option<Event> {
        let params = self.recovery_params()?;
        let inset = &params.composition.as_ref()?.secondary_input_id;
        let active = self.session.as_ref()?.active.as_str();
        let output = if active == super::STANDBY_LEG_ID {
            "standby"
        } else if active == inset {
            "the secondary camera"
        } else if Some(active) == self.layout_main(params) {
            "the main camera"
        } else {
            "a backup camera"
        };
        self.intent.resume_attempts = self.intent.resume_attempts.saturating_add(1);
        (self.intent.resume_attempts == MAX_RESUME_ATTEMPTS)
            .then(|| max_resume_attempts_notice(output))
    }

    /// Prefer the other member on attributed loss. The selector can also run
    /// on standby if neither camera survives the launch.
    pub(super) fn layout_survivor(
        &self,
        intended: &StartParams,
        failure: &EngineError,
    ) -> Option<StartParams> {
        let EngineError::CaptureUnavailable { capture_causes, .. } = failure else {
            return None;
        };
        let main = self.layout_main(intended)?;
        let inset = &intended.composition.as_ref()?.secondary_input_id;
        let lost = |id: &str| capture_causes.iter().any(|entry| entry.device == id);
        if lost(main) {
            return suspend_to_secondary_projection(intended);
        }
        lost(inset).then(|| StartParams {
            input_id: Some(main.to_owned()),
            composition: None,
            video_passthrough: Some(cerastream_ipc::messages::VideoPassthrough::Off),
            ..intended.clone()
        })
    }

    /// The serving role is independent of whether the inset is lost,
    /// newly chosen or already back and waiting for the layout dwell.
    pub(super) fn serving_layout_main(&self, params: &StartParams) -> Option<&str> {
        let session = self.session.as_ref()?;
        let main = self.layout_main(params)?;
        (session.active == main
            && session
                .legs
                .iter()
                .any(|leg| leg.is_capture && leg.id == main))
        .then_some(session.active.as_str())
    }

    /// Enter the wait only for the existing lost inset. A later inset
    /// edit still goes through admission but keeps the main-only graph.
    pub(super) fn project_layout_main(&self, params: &StartParams) -> Option<&str> {
        let inset = &params.composition.as_ref()?.secondary_input_id;
        let intended = self.intent.intended.as_ref()?;
        let old = intended.composition.as_ref()?;
        let session = self.session.as_ref()?;
        // During the grace period active still names the lost main. Rebuild
        // with the remaining input, keeping the ordered pair in intent.
        if session.composition.as_ref().is_some_and(|c| c.is_down())
            && session.cameras.is_lost(&session.active)
            && session
                .cameras
                .place(&old.secondary_input_id)
                .is_some_and(|p| p.is_open())
            && params.input_id == intended.input_id
        {
            return Some(&old.secondary_input_id);
        }
        // The explicit inset takes the returned Auto pick's place. Keep the
        // other layout camera on air, not the first camera in discovery.
        if params.input_id.is_none()
            && session.active == old.secondary_input_id
            && session.active != *inset
            && session
                .cameras
                .pick()
                .is_some_and(|pick| pick.is_open() && pick.id() == inset)
        {
            return Some(&session.active);
        }
        if self.intent.waiting_for_inset
            || (old.secondary_input_id == *inset && self.cameras().is_lost(inset))
        {
            self.serving_layout_main(params)
        } else {
            None
        }
    }

    /// An output edit can put the inset on air without giving it the
    /// main camera's capture preset. Keep that preset for the main's rejoin.
    pub(super) fn layout_mode_owner(
        &self,
        intended: &StartParams,
        projection: &StartParams,
    ) -> Option<String> {
        let previous = self.intent.intended.as_ref()?;
        let inset = &intended.composition.as_ref()?.secondary_input_id;
        if self.rebuild.output_edit != Some(super::small_backup::OutputEdit::Encoded)
            || projection.composition.is_some()
            || projection.input_id.as_ref() != Some(inset)
            || !self.rebuild.named().is_empty()
            || self.rebuild.cover_format.is_some()
            || intended.input_id != previous.input_id
            || intended.input_mode != previous.input_mode
            || intended.pipeline != previous.pipeline
        {
            return None;
        }
        self.layout_main(intended).map(str::to_owned)
    }

    /// Picking the inset without supplying a new layout exchanges the roles.
    /// Only the proposed settings change here; rollback still owns the old pair.
    pub(super) fn order_layout_pick(
        &self,
        base: &StartParams,
        next: &mut StartParams,
    ) -> Result<(), cerastream_ipc::error::EngineError> {
        if let Some(layout) = &mut next.composition {
            if next.input_id.as_ref() == Some(&layout.secondary_input_id) {
                let main = self.layout_main(base).ok_or_else(|| {
                    super::composition::secondary_unavailable(&layout.secondary_input_id)
                })?;
                main.clone_into(&mut layout.secondary_input_id);
            }
        }
        Ok(())
    }

    /// Automatic is a preference, not permission to choose a different
    /// camera from discovery when the layout comes back.
    pub(super) fn layout_main<'a>(&'a self, params: &'a StartParams) -> Option<&'a str> {
        let inset = &params.composition.as_ref()?.secondary_input_id;
        let main = params
            .input_id
            .as_deref()
            .or_else(|| self.cameras().pick().map(|place| place.id()))?;
        (main != inset).then_some(main)
    }
}

// The planner uses the later open for the dwell. Admission compares both
// opens so a new attachment cannot spend the preceding one's dwell.
pub(super) fn layout_opens(inner: &Inner) -> Option<(Instant, Option<Instant>)> {
    let session = inner.session.as_ref()?;
    let params = inner.recovery_params()?;
    let main = inner.layout_main(params)?;
    let inset = &params.composition.as_ref()?.secondary_input_id;
    if session.cameras.is_lost(inset) || session.cameras.stands_in(main) {
        return None;
    }
    let times = &session.rebind.as_ref()?.committed_at;
    Some((*times.get(main)?, times.get(inset).copied()))
}

fn build_snapshot(inner: &Inner) -> SuspendSnapshot {
    let composition_intended = inner
        .recovery_params()
        .is_some_and(|params| params.composition.is_some());
    let suspension_kind = inner.intent.projection_kind();
    let resume_attempts = inner.intent.resume_attempts;
    let pending_present = inner.intent.pending.is_some();
    let change_in_flight = inner.change_in_flight;
    let Some(session) = inner.session.as_ref() else {
        return SuspendSnapshot {
            composition_intended,
            in_composition_mode: false,
            covers: false,
            down_since: None,
            both_lost: false,
            suspension_kind,
            resume_attempts,
            primary_committed_at: None,
            session_present: false,
            pending_present,
            change_in_flight,
        };
    };
    let in_composition_mode = session.mode == SessionMode::Composition;
    let layout = session.composition.as_ref();
    let down_since = layout.and_then(super::composition::CompositionSession::down_since);
    // An inset opened with the graph shares the main camera's clock.
    let mut primary_committed_at =
        layout_opens(inner).map(|(main, inset)| inset.map_or(main, |at| main.max(at)));
    if let Some(layout) = layout.filter(|_| session.covering()) {
        // Nobody sees whether the camera behind the inset sends. So its pictures count, not its open.
        let sends = session.sends_since(&layout.primary_input_id);
        primary_committed_at = primary_committed_at.zip(sends).map(|(at, own)| at.max(own));
    }
    SuspendSnapshot {
        composition_intended,
        in_composition_mode,
        covers: layout.is_some_and(|own| own.cover != Cover::Unused),
        down_since,
        both_lost: layout.is_some_and(|own| own.draws_alone)
            && !session.legs.iter().any(|leg| leg.is_capture),
        suspension_kind,
        resume_attempts,
        primary_committed_at,
        session_present: true,
        pending_present,
        change_in_flight,
    }
}
