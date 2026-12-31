//! Internal capture transitions: a SEPARATE transaction path from `change-config`
//! (Todo 10).
//!
//! `change-config` is an OPERATOR transaction: it has an RPC caller waiting on
//! the result, and its `run_change`/`rollback`/`terminal_idle` machinery is built
//! around that (an `attempt_id`, a `ConfigChangeResult`, a rollback target that
//! must have PROVEN itself under direct operator observation). An internal
//! transition has none of that — nothing is waiting on it, its trigger is a
//! capture-loss or -recovery signal (todo 7's standby leg, and later todos'
//! composition/passthrough loss policies), and its "rollback" target when it
//! fails is not the last known-good config but a black-screen SAFE HARBOR that
//! keeps the stream itself alive while the operator's real intent stays
//! unreachable. Reusing `run_change`/`rollback`/`terminal_idle` for this would
//! either corrupt the known-good store with a projection the operator never
//! asked for, or silently rely on machinery a `stop` mid-flight was never
//! designed to preempt. So this is a genuinely separate transaction, sharing
//! only the primitives that are safe to share: the SAME `change_in_flight`
//! claim (a concurrent `change-config` must still be refused, and vice versa —
//! there is exactly one `Engine.lifecycle`-guarded transaction at a time), the
//! SAME `Engine.lifecycle` mutex, and the SAME `teardown_bounded`/`start_locked`
//! primitives every other transaction is built from.
//!
//! ## The one invariant that most needs to survive a refactor
//!
//! `start_locked` is called as ONE attempt and its `Result` is awaited straight
//! through — NEVER wrapped in a `timeout`/`select!`. [`super::change_policy`]'s
//! doc already explains why (`build`/`connect`/`play` are declared to DOMINATE
//! their own internal bounds rather than being timer-enforced a second time):
//! abandoning a half-built GStreamer pipeline mid-`start_locked` would leave a
//! PLAYING graph still holding the capture device with nothing left to tear it
//! down — exactly the "the engine keeps a camera open until the operator
//! power-cycles it" failure this whole plan exists to prevent. Cancellation is
//! therefore checked ONLY BETWEEN phases (before the mandatory teardown that
//! always precedes a transition attempt, and again before/after the
//! primary/safe-harbor `start_locked` calls) — never during one.
//!
//! ## The five outcomes
//!
//! - **success**: the projection reached PLAYING and satisfied the outcome
//!   gate. `suspension` is updated from the requested `kind`
//!   ([`super::intent::suspension_after_success`]) and the queued transition
//!   marker is cleared. Only authority subscribers get an additional edge.
//! - **gate failure → safe harbor**: the projection failed (build, connect,
//!   the PLAYING wait, or the outcome gate). The failed candidate is retired
//!   FIRST (a committed-but-ungated session still holds a live pipeline), then
//!   prefer the surviving layout member or the pre-adaptation output. A failed
//!   camera fallback can use its remaining budget for a device-free selector.
//!   A test-pattern harbor needs a separate recovery tick.
//! - **cancelled**: an operator `stop` set the cancellation flag before the
//!   NEXT phase boundary. Anything already committed is retired through the
//!   NORMAL retained-retirement path (`Engine::retire_session` +
//!   `teardown_bounded`) — there is no special stop-during-transition unwind.
//! - **safe-harbor-also-fails**: the standby projection itself failed to reach
//!   or hold PLAYING. Terminal.
//! - **teardown-timeout / no-admission**: a `teardown_bounded` call in this
//!   attempt overran its budget. Terminal.
//!
//! The three non-success terminals each publish EXACTLY ONE `Idle` status and
//! request the persisted-audio-backend restore from the release owner. Idle is
//! not an acknowledgment: retirement may still own the graph after a timeout.
//! The two FAILURE terminals (safe-harbor-also-fails,
//! teardown-timeout/no-admission) additionally publish one
//! `Event::Error { code: capture_video_error, .. }` — reusing the existing
//! code, never inventing a new one. `Event::ConfigChange` is NEVER published
//! from this module, for any outcome — that event belongs exclusively to the
//! operator `change-config` transaction.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::TransitionKind;
use cerastream_ipc::messages::{StartParams, StreamState};
use cerastream_ipc::start_attempt::StartAttemptId;
use tokio::time::Instant;

use super::capture_resilience::StartOrigin;
use super::change_policy::ChangeDeadlines;
use super::intent::{copy_live_controls, standby_only_projection};
use super::launch_watch::Outcome;
use super::{Engine, Inner, Session};

mod status;
use status::{internal_transition_failed_error, publish_terminal_idle, transition_status_event};

pub(super) struct ActiveTransition {
    stream_id: Option<StartAttemptId>,
    cancel: Arc<AtomicBool>,
    waiting_adaptation: Option<WaitingAdaptation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitingAdaptation {
    Pending,
    Withdrawn,
}

impl Inner {
    pub(super) fn withdraw_rate_adaptation(&mut self) {
        self.intent
            .pending
            .take_if(|request| request.is_quality_adaptation());
        if let Some(adaptation) = self
            .capture_transition
            .as_mut()
            .and_then(|transition| transition.waiting_adaptation.as_mut())
        {
            // Re-enabling adaptation must not revive this particular request.
            *adaptation = WaitingAdaptation::Withdrawn;
        }
    }

    pub(super) fn capture_transition_for(&self, id: &StartAttemptId) -> bool {
        self.capture_transition
            .as_ref()
            .and_then(|transition| transition.stream_id.as_ref())
            == Some(id)
    }

    pub(super) fn cancel_capture_transition(&self) {
        if let Some(transition) = &self.capture_transition {
            transition.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// Releases the in-flight claim on EVERY exit path, including a panic —
/// mirrors `config_change.rs::ChangeClaim` exactly: same `Inner.change_in_flight`
/// field, same all-paths-release contract, so a concurrent operator
/// `change-config` is refused `AlreadyStreaming` identically regardless of which
/// transaction claimed first. A distinct type only because `ChangeClaim` itself
/// is private to `config_change.rs`, which this todo may only touch for its
/// "merge base" — not to widen that struct's visibility.
struct InternalClaim<'a> {
    cancel: Arc<AtomicBool>,
    inner: Arc<parking_lot::Mutex<super::Inner>>,
    bus: Arc<std::sync::OnceLock<cerastream_ipc::EventBus>>,
    lifecycle: Option<super::runner::LifecycleGuard<'a>>,
    #[cfg(test)]
    clear_barrier: Option<RecoveryClearBarrier>,
}

#[cfg(test)]
pub(super) type RecoveryClearBarrier = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

impl Drop for InternalClaim<'_> {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        // A queued lifecycle holder can wake here, but cannot change the
        // owner under inner until this claim's ordered clear is published.
        drop(self.lifecycle.take());
        if !inner
            .capture_transition
            .as_ref()
            .is_some_and(|claim| Arc::ptr_eq(&claim.cancel, &self.cancel))
        {
            return;
        }
        inner.capture_transition = None;
        inner.intent.route_reserved = false;
        inner.change_in_flight = false;
        inner.rebuild_cameras = Vec::new();
        inner.rebuild = Default::default();
        super::authority::publish_authority(&self.bus, &inner);
        #[cfg(test)]
        {
            drop(inner);
            if let Some((published, resume)) = self.clear_barrier.take() {
                if published.send(()).is_ok() {
                    tokio::task::block_in_place(|| {
                        let _ = resume.recv_timeout(std::time::Duration::from_secs(10));
                    });
                }
            }
        }
    }
}

// A graph can survive several losses and returns without changing generation.
// Keep the evidence that earned the request, not just the requested operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trigger {
    LayoutDown(std::time::Instant),
    AutomaticCut(std::time::Instant),
    Return(std::time::Instant, Option<std::time::Instant>),
    PassthroughLost,
    Harbor(cerastream_ipc::events::SuspensionKind),
}

impl Trigger {
    fn current(inner: &Inner, kind: TransitionKind, projection: &StartParams) -> Option<Self> {
        use cerastream_ipc::events::SuspensionKind;
        let session = inner.session.as_ref()?;
        let suspension = inner.intent.suspension;
        if let Some(harbor) = suspension.filter(|s| s.kind == TransitionKind::SafeHarbor) {
            return Some(Self::Harbor(harbor.suspension_kind));
        }
        match kind {
            TransitionKind::Suspend if session.is_passthrough() => {
                session.passthrough_lost.then_some(Self::PassthroughLost)
            }
            TransitionKind::Suspend => session
                .composition
                .as_ref()?
                .down_since()
                .map(Self::LayoutDown),
            TransitionKind::Adapt => session
                .automatic_failover
                .as_ref()
                .filter(|cut| cut.input_id == session.active)
                .map(|cut| Self::AutomaticCut(cut.since)),
            TransitionKind::Resume => {
                if inner.intent.projection_kind() != Some(TransitionKind::Suspend) {
                    return None;
                }
                if projection.composition.is_some() {
                    let (main, inset) = super::composition_suspend::layout_opens(inner)?;
                    Some(Self::Return(main, inset))
                } else {
                    if suspension?.suspension_kind != SuspensionKind::PassthroughSourceAbsent {
                        return None;
                    }
                    let since = super::passthrough_suspend::rejoined(
                        session,
                        projection.input_id.as_deref()?,
                    )?;
                    Some(Self::Return(since, None))
                }
            }
            TransitionKind::Restore => {
                if suspension?.kind != TransitionKind::Adapt {
                    return None;
                }
                let id = session.cameras.pick()?.id();
                Some(Self::Return(
                    *session.rebind.as_ref()?.committed_at.get(id)?,
                    None,
                ))
            }
            // Safe harbor is a fallback inside the admitted transaction.
            TransitionKind::SafeHarbor => None,
        }
    }
}

impl super::intent::InternalRequest {
    fn still_earned(&self, engine: &Engine, inner: &Inner, session: &Session) -> bool {
        if Trigger::current(inner, self.kind, &self.projection) != self.trigger {
            return false;
        }
        let available = |id: &str| {
            let graph = &session.picture.graph;
            let open = session.leg_pad(id).and_then(|pad| graph.token(pad));
            let state = graph.state.lock();
            let lost =
                state.changed.contains_key(id) || open.is_some_and(|token| state.failed(token));
            drop(state);
            !lost && !super::rate_adapt::capture_loss_observed(engine, session, id)
        };
        match self.trigger {
            Some(Trigger::Return(..)) => {
                if let Some(id) = &self.restore_input_id {
                    return available(id);
                }
                let Some(id) = self.projection.input_id.as_deref() else {
                    return false;
                };
                match &self.projection.composition {
                    Some(layout) => available(id) && available(&layout.secondary_input_id),
                    None => available(session.cameras.home_id().unwrap_or(id)),
                }
            }
            Some(Trigger::AutomaticCut(_)) => available(&session.active),
            // Direct requests with no camera dependency still require the
            // same graph, operator order and unchanged trigger above.
            Some(Trigger::LayoutDown(_) | Trigger::PassthroughLost | Trigger::Harbor(_)) | None => {
                true
            }
        }
    }
}

impl Engine {
    /// Store a capture-loss/-recovery signal for the supervision loop to act on.
    /// ONLY stores `pending` (latest-wins) — no execution, no lock ordering
    /// beyond `inner` itself, so it is safe to call from any context, including
    /// one that already holds `inner`.
    pub(crate) fn request_internal_transition(
        inner: &mut super::Inner,
        kind: TransitionKind,
        projection: StartParams,
    ) {
        if inner.operator_stop_matched() {
            return;
        }
        let trigger = Trigger::current(inner, kind, &projection);
        inner
            .intent
            .set_pending(kind, projection, inner.counter)
            .trigger = trigger;
    }

    /// Supervision-loop tick: promote a queued internal-transition request into
    /// a spawned execution task. Never runs the transaction itself on this
    /// thread and never `block_on`s — `handle` is the run loop's own
    /// `tokio::runtime::Handle`, passed in exactly like
    /// `memory_policy::maintenance::Maintenance::tick` already is.
    pub(crate) fn internal_transition_tick(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
    ) -> bool {
        let mut inner = self.inner.lock();
        if inner.transition_scheduled
            || inner.operator_stop_matched()
            || inner.change_in_flight
            || inner.retiring.is_some()
            || inner.intent.pending.is_none()
        {
            return false;
        }
        inner.transition_scheduled = true;
        drop(inner);
        let Ok(permit) = self.lifecycle_jobs.admit() else {
            self.inner.lock().transition_scheduled = false;
            return false;
        };
        let engine = Arc::clone(self);
        handle.spawn(async move {
            let _permit = permit;
            run_internal_transition(engine).await;
        });
        true
    }
}

/// Run `start_locked(projection, Internal)` as ONE attempt and, only if it
/// reaches PLAYING, poll the outcome gate. Never wrapped in a timeout — see
/// the module doc.
async fn attempt_and_gate(
    engine: &Engine,
    projection: StartParams,
    deadlines: ChangeDeadlines,
    require_passthrough: bool,
    settle: impl FnOnce(&mut Inner, Outcome),
) -> Result<(), EngineError> {
    let binding = engine.inner.lock().intent.bound_audio.clone();
    engine
        .start_locked(projection, StartOrigin::Internal, binding)
        .await?;
    if require_passthrough
        && !engine
            .inner
            .lock()
            .session
            .as_ref()
            .is_some_and(Session::is_passthrough)
    {
        return Err(EngineError::Internal("passthrough did not resume".into()));
    }
    engine
        .program_outcome(None, deadlines, false, |inner, outcome| {
            // A probe can leave the compositor running without its inset.
            // Its pictures cannot prove the pair or cancel the return.
            let missing = inner.session.as_ref().and_then(|session| {
                let inset = &session.composition.as_ref()?.secondary_input_id;
                session.cameras.is_lost(inset).then_some(inset)
            });
            if let Some(inset) = missing {
                return Err(super::composition::secondary_unavailable(inset));
            }
            if inner.rebuild.device_free {
                if let Some(session) = inner.session.as_mut() {
                    engine.spawn_audio(session);
                }
            }
            settle(inner, outcome);
            Ok(())
        })
        .await
        .map_err(|reason| {
            engine
                .inner
                .lock()
                .session
                .as_ref()
                .and_then(Session::rollback_camera_error)
                .unwrap_or(EngineError::Internal(reason))
        })?
}

/// Retire whatever session is currently committed (a no-op when there is none)
/// and wait for it under the bound — the SAME retained-retirement path every
/// other transaction's teardown goes through. A clean exit returns the deadline
/// so a terminal restore spends only the remaining teardown time.
async fn retire_and_wait(engine: &Engine, deadlines: ChangeDeadlines) -> Option<Instant> {
    let due = std::time::Instant::now() + deadlines.teardown();
    let deadline = engine.inner.lock().rebuild.limit(due).into();
    engine.known_good.lock().forget_candidate();
    engine.retire_session();
    engine
        .teardown_until(deadline)
        .await
        .ok()
        .map(|()| deadline)
}

async fn finish_terminal(engine: &Engine, deadline: Option<Instant>) {
    #[cfg(test)]
    engine.runner.seams.terminal_handoff().await;
    engine.settle_terminal_audio(deadline).await;
    publish_terminal_idle(engine);
}

/// The spawned execution task. See the module doc for the full outcome table.
async fn run_internal_transition(engine: Arc<Engine>) {
    let cancel = Arc::new(AtomicBool::new(false));
    // Built before the claim and inert until its transition is installed, so an
    // unwind anywhere after the claim drops `inner` first and then releases it.
    let mut claim = InternalClaim {
        cancel: Arc::clone(&cancel),
        inner: Arc::clone(&engine.inner),
        bus: Arc::clone(&engine.bus),
        lifecycle: None,
        #[cfg(test)]
        clear_barrier: None,
    };
    let (mut request, camera_order) = {
        let mut inner = engine.inner.lock();
        inner.transition_scheduled = false;
        if inner.change_in_flight || inner.retiring.is_some() || inner.operator_stop_matched() {
            return;
        }
        let Some(request) = inner.intent.take_pending() else {
            return;
        };
        // Do not attribute a queued request from an earlier graph to a successor.
        let stream_id = if inner.counter == request.generation
            && inner.state == StreamState::Streaming
            && inner.session.is_some()
        {
            inner.current_stream().map(|(id, _)| id)
        } else {
            None
        };
        inner.capture_transition = Some(ActiveTransition {
            stream_id,
            cancel: Arc::clone(&cancel),
            waiting_adaptation: request
                .is_quality_adaptation()
                .then_some(WaitingAdaptation::Pending),
        });
        inner.claim_in_flight();
        engine.publish_authority(&inner);
        #[cfg(test)]
        super::config_change::change_panic(&engine, "internal-claimed");
        (request, inner.intent.camera_order)
    };
    #[cfg(test)]
    {
        claim.clear_barrier = engine.recovery_clear_barrier.lock().take();
    }
    claim.lifecycle = Some(engine.lifecycle.lock().await);
    if cancel.load(Ordering::SeqCst) || engine.lifecycle_jobs.check_open().is_err() {
        return;
    }
    engine.see_now();
    // A stop() may have won the lifecycle race while we waited for it.
    let (on_air, passthrough_cover) = {
        let mut inner = engine.inner.lock();
        if inner.state != StreamState::Streaming
            || inner.counter != request.generation
            || inner.intent.camera_order != camera_order
        {
            return;
        }
        let Some(session) = inner.session.as_ref() else {
            return;
        };
        if !request.still_earned(&engine, &inner, session) {
            // No attempt ran. Leave the return budget and dwell planner alone.
            if request.restore_input_id.is_some() {
                inner.rate_adapt_restore_pending = false;
            }
            return;
        }
        if !inner.intent.unconfirmed {
            session.remember_running_cameras(&mut request.projection);
        }
        let held = session.held_devices();
        let mut rebuild = super::held_devices::Rebuild::replacing(&inner);
        rebuild.picked.clear();
        let suspends = request.kind == TransitionKind::Suspend;
        let intended = inner.recovery_params();
        let layout = intended.is_some_and(|own| own.composition.is_some());
        let passthrough_cover = inner
            .current_params
            .as_ref()
            .filter(|_| {
                request.kind == TransitionKind::Resume
                    && !layout
                    && session.active != super::STANDBY_LEG_ID
                    // The returning camera cannot cover its own loss.
                    && !session.cameras.is_pick(&session.active)
                    && session.rebind.is_some()
            })
            .cloned();
        rebuild.stands_in = suspends || request.kind == TransitionKind::Adapt;
        rebuild.adapted = request.kind == TransitionKind::Adapt;
        rebuild.suspends_passthrough = suspends && !layout;
        rebuild.link = engine.kept_link(Some(session), &request.projection);
        let primary = rebuild.cameras.pick().map(|own| own.id().to_owned());
        rebuild.layout_primary = primary.filter(|_| suspends && layout);
        // Admit teardown under the same lock as reload. Once admitted, the
        // transaction must finish normally rather than discard its replacement.
        let adaptation = inner
            .capture_transition
            .as_mut()
            .and_then(|transition| transition.waiting_adaptation.take());
        if adaptation == Some(WaitingAdaptation::Withdrawn) {
            return;
        }
        // Every other camera is still in discovery, which must not delay the teardown.
        inner.intent.route_reserved = true;
        inner.rebuild_cameras = held;
        inner.rebuild = rebuild;
        let on_air = inner
            .adapted_backup()
            .filter(|p| p.locked_size.is_some())
            .cloned();
        (on_air, passthrough_cover)
    };
    let deadlines = *engine.change_deadlines.lock();
    let since_ms = engine.now_ms();
    if let Some(status) = transition_status_event(&engine, request.kind, since_ms) {
        engine.publish(status);
    }

    // Phase boundary: the mandatory teardown of the CURRENT (about to be
    // replaced) session always runs first, whether or not this attempt ends up
    // cancelled or successful.
    let Some(teardown_end) = retire_and_wait(&engine, deadlines).await else {
        if handover(&engine) {
            return;
        }
        finish_terminal(&engine, None).await;
        engine.publish(internal_transition_failed_error("teardown_timeout"));
        return;
    };
    if handover(&engine) {
        return;
    }

    // Phase boundary: between the teardown that just ran and the primary start
    // attempt — the checkpoint the fast stop-during-transition path reaches.
    if cancel.load(Ordering::SeqCst) {
        finish_terminal(&engine, Some(teardown_end)).await;
        return;
    }

    let adapting = request.is_quality_adaptation();
    let mut projection = request.projection;
    let require_passthrough = {
        // Lifecycle still owns the same stream; retirement closed live graph writes.
        let inner = engine.inner.lock();
        inner.recovery_params().is_some_and(|intended| {
            copy_live_controls(intended, &mut projection);
            projection.audio.clone_from(&intended.audio);
            request.kind == TransitionKind::Resume
                && intended.video_passthrough
                    != Some(cerastream_ipc::messages::VideoPassthrough::Off)
                && intended.composition.is_none()
        })
    };
    // A different playable camera can satisfy the ordinary frame gate. It
    // cannot prove a return to the primary at the original output size.
    // Nor can a stand-in that was refused once open a moment later. The same settings then wait on
    // one black graph, and each camera's own rejoin tries it again, with growing pauses.
    let waits = match request.kind {
        TransitionKind::Adapt => !adapting,
        kind => kind == TransitionKind::Suspend && request.trigger.is_some(),
    };
    let device_free = waits.then(|| projection.clone());
    let target = projection.input_id.clone();
    let primary = attempt_and_gate(
        &engine,
        projection,
        deadlines,
        require_passthrough,
        |inner, outcome| {
            inner.settle_claimed();
            let missed_primary = on_air.is_some()
                && request
                    .restore_input_id
                    .as_ref()
                    .is_some_and(|id| inner.session.as_ref().is_none_or(|s| &s.active != id));
            if outcome == Outcome::Live || missed_primary {
                // Black covers for the layout too: a cover that sends nothing still waits for the pair.
                if request.kind == TransitionKind::Suspend {
                    inner.settle_deviation(Some(TransitionKind::Suspend), since_ms);
                }
                inner.intent.projection_diverged = true;
                inner.rate_adapt_restore_pending = false;
                inner.report_suspension();
                return;
            }
            inner.settle_deviation(Some(request.kind), since_ms);
            if matches!(
                request.kind,
                TransitionKind::Suspend | TransitionKind::Resume
            ) {
                engine.propose_camera_recovery(inner);
            }
            inner.report_suspension();
            inner.intent.projection_diverged = inner
                .current_params
                .as_ref()
                .zip(inner.intent.intended.as_ref())
                .is_some_and(|(running, intended)| running != intended);
        },
    )
    .await;

    if handover(&engine) {
        return;
    }
    if cancel.load(Ordering::SeqCst) {
        // A bounded wait cannot grant release if retirement still owns it.
        let teardown_end = retire_and_wait(&engine, deadlines).await;
        finish_terminal(&engine, teardown_end).await;
        return;
    }

    let Err(failure) = primary else {
        engine.confirm_live_candidate();
        return;
    };
    note_refusal(&engine, request.kind, target.as_deref(), &failure);

    // The primary attempt failed (build/connect/play or the outcome gate).
    // Retire whatever it may have committed FIRST — a committed session that
    // failed its gate is still a live pipeline holding the capture device.
    let Some(teardown_end) = retire_and_wait(&engine, deadlines).await else {
        if handover(&engine) {
            return;
        }
        finish_terminal(&engine, None).await;
        engine.publish(internal_transition_failed_error("teardown_timeout"));
        return;
    };
    if handover(&engine) {
        return;
    }
    if cancel.load(Ordering::SeqCst) {
        finish_terminal(&engine, Some(teardown_end)).await;
        return;
    }

    let intended = engine.inner.lock().recovery_params().cloned();
    let Some(intended) = intended else {
        finish_terminal(&engine, Some(teardown_end)).await;
        engine.publish(internal_transition_failed_error(
            "no operator intent recorded",
        ));
        return;
    };
    let intended = on_air.unwrap_or(intended);
    let survivor = if request.kind == TransitionKind::Resume {
        engine.inner.lock().layout_survivor(&intended, &failure)
    } else {
        None
    };
    let (fallback, harbor_params) = if let Some(camera) = survivor {
        let mut inner = engine.inner.lock();
        if camera.input_id.as_deref() != inner.layout_main(&intended) {
            inner.rebuild.layout_primary = inner.layout_main(&intended).map(str::to_owned);
        }
        (TransitionKind::Suspend, camera)
    } else if let Some(mut cover) = passthrough_cover {
        copy_live_controls(&intended, &mut cover);
        cover.audio.clone_from(&intended.audio);
        cover.video_passthrough = Some(cerastream_ipc::messages::VideoPassthrough::Off);
        let mut inner = engine.inner.lock();
        inner.rebuild.suspends_passthrough = true;
        inner.rebuild.passthrough_return = None;
        inner.intent.resume_attempts = inner.intent.resume_attempts.saturating_add(1);
        (TransitionKind::Suspend, cover)
    } else if let Some(stand_in) = device_free {
        // The backup failed too. Keep its output and rejoin routes, not a test pattern.
        engine.inner.lock().rebuild.device_free = true;
        (request.kind, stand_in)
    } else if adapting {
        let mut original = intended;
        original.video_passthrough = Some(cerastream_ipc::messages::VideoPassthrough::Off);
        engine.inner.lock().rebuild.adapted = false;
        (TransitionKind::Restore, original)
    } else {
        let source_default = match engine.source_default_resolution(&intended) {
            Ok(source_default) => source_default,
            Err(error) => {
                finish_terminal(&engine, Some(teardown_end)).await;
                engine.publish(internal_transition_failed_error(&error.to_string()));
                return;
            }
        };
        (
            TransitionKind::SafeHarbor,
            standby_only_projection(&intended, source_default),
        )
    };
    run_fallback(
        &engine,
        &cancel,
        fallback,
        harbor_params,
        deadlines,
        since_ms,
    )
    .await;
}

async fn run_fallback(
    engine: &Engine,
    cancel: &AtomicBool,
    fallback: TransitionKind,
    fallback_params: StartParams,
    deadlines: ChangeDeadlines,
    since_ms: u64,
) {
    {
        let mut inner = engine.inner.lock();
        inner.rebuild.stands_in = true;
        inner.rebuild.rollback_until = Some(
            std::time::Instant::now()
                + std::time::Duration::from_millis(deadlines.start_bound_ms()),
        );
    }
    loop {
        let mut notice = None;
        let result = attempt_and_gate(
            engine,
            fallback_params.clone(),
            deadlines,
            false,
            |inner, outcome| {
                inner.settle_claimed();
                inner.settle_deviation(Some(fallback), since_ms);
                // Count once, after either survivor or its device-free retry settles.
                // Safe harbor is counted on the next composition tick instead.
                if fallback == TransitionKind::Suspend && !inner.rebuild.suspends_passthrough {
                    notice = inner.note_layout_failure();
                }
                if outcome == Outcome::Live {
                    inner.intent.projection_diverged = true;
                    inner.report_suspension();
                    return;
                }
                if fallback == TransitionKind::Suspend {
                    engine.propose_camera_recovery(inner);
                }
                inner.report_suspension();
                inner.intent.projection_diverged = inner
                    .current_params
                    .as_ref()
                    .zip(inner.intent.intended.as_ref())
                    .is_some_and(|(running, intended)| running != intended);
            },
        )
        .await;
        if handover(engine) {
            return;
        }
        if cancel.load(Ordering::SeqCst) {
            let teardown_end = retire_and_wait(engine, deadlines).await;
            finish_terminal(engine, teardown_end).await;
            return;
        }
        if result.is_ok() {
            if let Some(notice) = notice {
                engine.publish(notice);
            }
            if fallback == TransitionKind::Suspend {
                engine.confirm_live_candidate();
            }
            return;
        }

        let torn_down = retire_and_wait(engine, deadlines).await;
        if handover(engine) {
            return;
        }
        if torn_down.is_some() && fallback != TransitionKind::SafeHarbor {
            let mut inner = engine.inner.lock();
            if !cancel.load(Ordering::SeqCst)
                && !inner.quarantined()
                && !inner.rebuild.device_free
                && inner
                    .rebuild
                    .rollback_until
                    .is_some_and(|end| std::time::Instant::now() < end)
                && engine.kept_capture.unrelated_free()
            {
                inner.rebuild.device_free = true;
                continue;
            }
        }
        finish_terminal(engine, torn_down).await;
        engine.publish(internal_transition_failed_error(if torn_down.is_none() {
            "teardown_timeout"
        } else if fallback == TransitionKind::Suspend {
            "layout stand-in failed to establish"
        } else {
            "standby safe harbor failed to establish"
        }));
        return;
    }
}

/// Say why an automatic change came to nothing, once while the reason stays the same.
fn note_refusal(
    engine: &Engine,
    kind: TransitionKind,
    target: Option<&str>,
    failure: &EngineError,
) {
    let mut inner = engine.inner.lock();
    let reason = format!("{kind:?} to {}: {failure}", target.unwrap_or("auto"));
    if inner.intent.refusal.as_ref() != Some(&reason) {
        cerastream_core::jlog!(Warning, "automatic change refused: {reason}");
        inner.intent.refusal = Some(reason);
    }
}

fn handover(engine: &Engine) -> bool {
    commit_recovery(engine).is_none()
}

fn commit_recovery(engine: &Engine) -> Option<parking_lot::MutexGuard<'_, Inner>> {
    let mut inner = engine.inner.lock();
    if inner.operator_stop_matched() {
        engine.leave_to_stop(&mut inner);
        return None;
    }
    Some(inner)
}
