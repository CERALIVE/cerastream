//! Transactional live config change (Todo 9) — `change-config`.
//!
//! There is no live-mutation path for capture geometry: resolution, framerate,
//! codec, pipeline profile and input device are all baked into the graph at build
//! time. Changing any of them therefore means REPLACING the session, and a naive
//! stop-then-start leaves the operator with a dead stream whenever the new
//! settings turn out to be unrealizable on the actual hardware.
//!
//! This module makes that replacement a TRANSACTION with exactly three possible
//! endings, each published as a typed `config-change` event:
//!
//! ```text
//!            ┌──────────┐
//!            │ applying │  (published once, after the lifecycle mutex is held)
//!            └────┬─────┘
//!    teardown → build → connect → PLAYING → outcome gate
//!                 │                              │
//!          gate satisfied                   gate failed
//!                 │                              │
//!            ┌────▼────┐                 known-good?  ── no ──┐
//!            │ applied │                      │ yes           │
//!            └─────────┘            teardown → restart → gate │
//!                                        │            │       │
//!                                    satisfied      failed    │
//!                                        │            │       │
//!                                  ┌─────▼────┐  ┌────▼───────▼────┐
//!                                  │ reverted │  │ rollback_failed │
//!                                  └──────────┘  └─────────────────┘
//!                                              live unconfirmed or Idle
//! ```
//!
//! Four properties are load-bearing, and each has a named test:
//!
//! 1. **The outcome gate is not "PLAYING".** A GStreamer pipeline reaches PLAYING
//!    long before anyone knows whether the capture device honours the requested
//!    mode; a camera asked for a format it cannot produce sits in PLAYING emitting
//!    nothing. `applied`/`reverted` are published only after the session PRODUCES
//!    frames — see [`super::change_policy::GateSample`]. A new config whose cameras
//!    all fail, so that it stands by on black where the replaced stream showed a
//!    camera, is refused the same way: black frames prove nothing about it. The
//!    rollback, like any live rebuild, may stand by on black
//!    ([`Engine::camera_origin`]).
//! 2. **No blind rollback.** The rollback target is a config that satisfied that
//!    same gate this process lifetime. With no such config, a failure goes STRAIGHT
//!    to `rollback_failed` — restarting against never-proven params would just be a
//!    second guess dressed up as a recovery.
//! 3. **At most ONE rollback attempt.** Retain a viable graph without
//!    confirmation rather than interrupt it for another attempt. Without a
//!    viable graph after rollback the engine goes Idle.
//! 4. **Every phase is bounded**, so the whole transaction has a worst-case bound
//!    the CeraUI-side orchestrator sizes its own timeout from — see
//!    [`super::change_policy::ChangeDeadlines`].

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::time::Instant;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, TransitionKind};
use cerastream_ipc::messages::{
    ChangeConfigParams, ChangeConfigResult, ConfigChangePhase, StartParams, StreamState,
    REASON_TEARDOWN_TIMEOUT,
};

use cerastream_core::sources::mode_barrier::{
    REASON_MODE_BARRIER_IDENTITY, REASON_MODE_BARRIER_TIMEOUT,
};
use cerastream_core::sources::{BarrierOutcome, DeviceKind, DiscoveredDevice, UsbIdentity};

mod barrier;
/// Whether a live capture-MODE switch needs the release → re-enumeration-barrier
/// transaction, and the bounded barrier that proves the node came back.
pub(crate) mod mode_switch;
mod picture;
mod promotion;
mod recovery;
/// The Apply's terminal exits: the rollback that ends Idle, and a Stop's cut-in.
mod terminal;
#[cfg(test)]
pub(in crate::engine) use terminal::{change_panic, CHANGE_PANIC, CLAIM_HELD};

use super::audio_mix::rebind::copy_bindings;
use super::capture::{network_leg, orientation, CaptureIntent};
use super::change_policy::{merge_delta, ChangeDeadlines, REASON_NO_KNOWN_GOOD};
use super::held_devices::Rebuild;
use super::launch_watch::Outcome;
use super::session::resolve_session_encode;
use super::stop_ledger::verdict::Terminal;
use super::teardown::TeardownTimeout;
use super::{Engine, Inner, Session};
use mode_switch::usb_identity_of;

#[cfg(test)]
#[path = "config_change/executor_tests.rs"]
mod executor_tests;

/// Native I/O replacements only; the real transaction and acceptance writers run.
#[cfg(test)]
type ChangeStart = dyn Fn(&Engine, &StartParams) -> Result<(), String> + Send + Sync;

#[cfg(test)]
pub(super) struct TestChangeIo {
    barrier: Option<UsbIdentity>,
    outcome: BarrierOutcome,
    start: Box<ChangeStart>,
    /// Retire the running session for real.
    retire: bool,
}

#[cfg(test)]
impl TestChangeIo {
    /// The real transaction and retirement, over `start` in place of the new graph.
    pub(super) fn starting(start: Box<ChangeStart>) -> Self {
        Self {
            barrier: None,
            outcome: BarrierOutcome::Timeout,
            start,
            retire: true,
        }
    }
}

/// Operator intent and the running projection may differ during a suspension.
struct PreparedChange {
    intended: StartParams,
    projection: StartParams,
    /// The intent both were derived from.
    claimed: Option<super::intent::LiveSnapshot>,
}

/// How often the outcome gate re-samples the session.
const GATE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Releases the in-flight claim on EVERY exit path, including a panic — a stuck
/// claim would refuse every future `change-config` for the life of the process.
/// A native job's custody shares it, so it drops with its last holder: what the
/// verdict still owes goes out, then the verdict and the claim go (r18 B2.5).
pub(in crate::engine) struct ChangeClaim {
    inner: Arc<Mutex<Inner>>,
    bus: Arc<std::sync::OnceLock<cerastream_ipc::EventBus>>,
    /// Set in the section that claims: the guard exists before the claim, so an
    /// unwind anywhere after it drops `inner` first and then releases it here.
    attempt: std::sync::OnceLock<String>,
}

/// Whether `session` shows a camera: one on its switch, or the one passthrough carries.
fn shows_camera(session: &Session) -> bool {
    session.is_passthrough() || session.legs.iter().any(|leg| leg.is_capture)
}

impl Drop for ChangeClaim {
    fn drop(&mut self) {
        let Some(attempt) = self.attempt.get() else {
            return;
        };
        let mut inner = self.inner.lock();
        terminal::release_change(&self.bus, &mut inner, attempt);
        inner.change_in_flight = false;
        inner.intent.route_reserved = false;
        inner.rebuild_cameras = Vec::new();
        inner.rebuild = Default::default();
        super::authority::publish_authority(&self.bus, &inner);
    }
}

impl Engine {
    /// Awaited straight through: never wrap it in a `timeout`, `select!` or abort.
    pub(crate) async fn change_config_impl(
        &self,
        mut delta: ChangeConfigParams,
    ) -> Result<ChangeConfigResult, EngineError> {
        if delta.is_empty() {
            return Err(EngineError::ParamsInvalid(
                "change-config requires at least one field to change".to_string(),
            ));
        }
        // Declared first so a permit still held at exit drops after `claim`: the
        // claim's fallback announcement goes out before the lifecycle release
        // kicks the runner (r18 B2.5). A live camera swap releases the permit
        // earlier, once its splice is staged (`camera_swap.rs`), so a Stop can
        // retire the session while the claim is still held. A Stop accepted on
        // this change's stream and path before the install decides `stopped` and
        // announces it in its accepting section; the swap then rolls back its
        // capture leg and returns that verdict without writing the layout back.
        let mut lifecycle;
        let picture = self.read_before_change(&delta).await?;
        let claim = Arc::new(ChangeClaim {
            inner: Arc::clone(&self.inner),
            bus: Arc::clone(&self.bus),
            attempt: std::sync::OnceLock::new(),
        });
        // Claim the transaction BEFORE reaching for the lifecycle mutex. Queueing a
        // second change behind the first would double the worst-case bound the
        // orchestrator sizes on, so a concurrent change is refused, not delayed.
        let (attempt_id, base, claimed, generation, suspension, live_composition, camera_order) = {
            let mut inner = self.inner.lock();
            if let Some(read) = &picture {
                read.check(&inner)?;
            }
            if inner.stop_cuts_in(super::authority::CutIn::Apply)
                || delta
                    .stream_id
                    .as_ref()
                    .is_some_and(|id| !inner.is_current_stream(id))
            {
                return Err(EngineError::NotStreaming);
            }
            if inner.change_in_flight {
                return Err(EngineError::AlreadyStreaming);
            }
            if inner.session.is_none() || inner.state != StreamState::Streaming {
                return Err(EngineError::NotStreaming);
            }
            let Some(running) = inner.current_params.as_ref() else {
                return Err(EngineError::NotStreaming);
            };
            if inner.intent.unconfirmed && inner.intent.intended.is_none() {
                return Err(EngineError::NotStreaming);
            }
            let base = inner.intent.merge_base(running);
            let camera_order = inner
                .session
                .as_ref()
                .and_then(|s| s.rebind.as_ref())
                .filter(|_| {
                    base.composition.is_none()
                        && delta.composition.as_ref().is_none_or(Option::is_none)
                })
                .map(|_| inner.intent.camera_order);
            let suspension = inner.intent.suspension;
            let live_composition =
                suspension.is_none() && delta.is_composition_only() && base.composition.is_some();
            let receipt = inner.stop_ledger.change.receipts.admission(&delta)?;
            inner.change_counter += 1;
            let attempt = delta
                .attempt_id
                .clone()
                .map_or_else(|| format!("cc-{}", inner.change_counter), String::from);
            let stream = inner.current_stream().map(|(stream, _)| stream);
            // The verdict: bound to the stream current now, cut on its own path.
            let path = if live_composition {
                super::authority::CutIn::Layout
            } else {
                super::authority::CutIn::Apply
            };
            if !inner
                .stop_ledger
                .change
                .admit(&attempt, stream.clone(), path, receipt)
            {
                return Err(EngineError::AlreadyStreaming);
            }
            let _ = claim.attempt.set(attempt.clone());
            inner.claim_in_flight();
            inner.rebuild.picked = super::change_policy::picked_cameras(&base, &delta);
            #[cfg(test)]
            terminal::change_panic(self, "claimed");
            if let Some(stream) = stream {
                self.preview_leg
                    .capture_geometry()
                    .register(stream, attempt.clone());
            }
            self.publish_authority(&inner);
            let claimed = inner.intent.live_snapshot();
            (
                attempt,
                base,
                claimed,
                inner.counter,
                suspension,
                live_composition,
                camera_order,
            )
        };
        #[cfg(test)]
        terminal::reach_claimed(self).await;
        self.await_picture_release().await?;
        self.see_now();
        // The stream only stands in for passthrough while the camera of that is away.
        let suspension = suspension.filter(|_| !self.pick_is_back());
        let mut cameras = self.stream_devices(&[]);
        cameras.retain(|device| device.kind == DeviceKind::Video);
        if let Some(read) = &picture {
            cameras = read.cameras(cameras);
        }
        // Camera-only rebuilds need no composition READY trial. Take lifecycle
        // before selecting the route, so a pick during the wait wins.
        lifecycle = if camera_order.is_some() {
            Some(self.lifecycle.lock().await)
        } else {
            None
        };
        let mut route = {
            let mut inner = self.inner.lock();
            if inner.counter != generation || inner.operator_stop_matched() {
                return Err(EngineError::NotStreaming);
            }
            if camera_order.is_some_and(|order| order != inner.intent.camera_order) {
                if picture.is_some() {
                    return Err(EngineError::NotStreaming);
                }
                delta.input_id = inner.intent.intended.as_ref().map(|p| p.input_id.clone());
            }
            let rebuild = Rebuild::replacing(&inner);
            inner.rebuild = rebuild;
            inner.rebuild_cameras = cameras;
            let route = recovery::select(
                &inner,
                &delta,
                &inner.rebuild_cameras,
                self.known_good.lock().confirmed_target().as_ref(),
            )?;
            inner.rebuild.stands_in = route.as_ref().is_some_and(recovery::Route::stands_in);
            inner.intent.route_reserved = route.is_some() || picture.is_some();
            route
        };

        let mut merged = merge_delta(&base, &delta);
        self.inner.lock().rebuild.resized = merged.resolution != base.resolution;
        self.apply_size(&delta, &mut merged, picture)?;
        let mut projection = match &mut route {
            Some(route) => route.candidate(&delta, &mut merged)?,
            None => super::intent::project(
                &merged,
                suspension,
                self.source_default_resolution(&merged)?,
            ),
        };
        let waits = route.is_none() && self.waits_through(suspension, &base, &merged, &projection);
        self.inner.lock().rebuild.stands_in |= waits;
        // Prevention first (the rollback is only the backstop): an unrealizable
        // request is refused with the stream STILL RUNNING and no `config-change`
        // event published at all, so a typo never costs a restart.
        if !super::output_size::needs_picture(&projection) {
            resolve_session_encode(self.platform, &projection)?;
        }
        if projection.orientation_owner.is_some() {
            let intent = super::capture::capture_intent_from_pipeline(&projection.pipeline)?;
            if intent != CaptureIntent::TestPattern && network_leg(intent).is_none() {
                let cameras = self.build_cameras();
                if let Some(session) = self
                    .inner
                    .lock()
                    .session
                    .as_ref()
                    .filter(|_| !route.as_ref().is_some_and(|r| r.unconfirmed))
                {
                    session.remember_running_cameras(&mut projection);
                }
                orientation::apply_camera_delta(self.platform, &mut projection, &delta, &cameras)?;
                let input = self.picture_input(&projection, &cameras)?;
                if let Some(device) = input.camera.as_ref() {
                    orientation::remember(&mut projection, device, input.exact);
                }
            } else {
                orientation::apply_camera_delta(self.platform, &mut projection, &delta, &[])?;
            }
            if !route
                .as_ref()
                .is_some_and(|r| r.unconfirmed && r.is_recovering())
            {
                merged
                    .orientation_owner
                    .clone_from(&projection.orientation_owner);
                merged.source_orientation = projection.source_orientation;
            }
        }
        let primary_input_id = if live_composition {
            self.inner
                .lock()
                .session
                .as_ref()
                .and_then(|session| session.composition.as_ref())
                .map(|composition| composition.primary_input_id.clone())
        } else {
            projection.input_id.clone()
        };
        if live_composition {
            if let Some(config) = projection.composition.as_ref() {
                super::composition::validate_request_with(
                    self.plan,
                    primary_input_id.as_deref(),
                    config,
                    &self.build_cameras(),
                    true, // the existing live compositor already passed READY
                )?;
            }
        } else {
            let _trial = self.lifecycle.trial();
            self.resolve_composition(
                primary_input_id.as_deref(),
                projection.composition.as_ref(),
                |_| self.admit_change_trial(&attempt_id),
            )?;
        }

        let deadlines = *self.change_deadlines.lock();
        if lifecycle.is_none() {
            lifecycle = Some(self.lifecycle.lock().await);
        }
        self.lifecycle_jobs.check_open()?;
        if route.is_some() {
            self.require_camera_rollback(deadlines).await?;
        }
        // A `stop` may have won the lifecycle race while we waited for it: its
        // verdict refuses `applying`, which otherwise goes out in this section.
        {
            let mut inner = self.inner.lock();
            // Even a change to another source may have to come back to this one, which
            // cannot start without its publisher, and then the stream would end.
            picture::check_video(&inner)?;
            if inner.session.is_none()
                || inner.state != StreamState::Streaming
                || inner.counter != generation
                || !inner.stop_ledger.change.mark_applying(&attempt_id)
            {
                return Err(EngineError::NotStreaming);
            }
            inner.rebuild.link = self.kept_link(inner.session.as_ref(), &projection);
            inner.intent.route_reserved = true;
            self.publish(Event::config_change(
                &attempt_id,
                ConfigChangePhase::Applying,
                None,
            ));
        }
        let live = delta.composition.filter(|_| live_composition).flatten();
        let work = async {
            if let Some(composition) = live {
                let live = || {
                    self.live_change(
                        &attempt_id,
                        projection,
                        merged,
                        composition,
                        Some((&claim, &mut lifecycle)),
                    )
                };
                return if tokio::runtime::Handle::current().runtime_flavor()
                    == tokio::runtime::RuntimeFlavor::MultiThread
                {
                    tokio::task::block_in_place(live)
                } else {
                    live()
                };
            }
            self.apply_change(
                &attempt_id,
                PreparedChange {
                    intended: merged,
                    projection,
                    claimed,
                },
                deadlines,
                route.as_ref(),
            )
            .await
        };
        match terminal::Unwinding(Box::pin(work)).await {
            Ok(result) => Ok(result),
            Err(_) => {
                cerastream_core::jlog!(Error, "change-config {attempt_id}: its work unwound");
                Ok(self.change_unwound(&attempt_id).await)
            }
        }
    }

    /// Test entry: an Apply driven without `change-config`'s claim holds its own
    /// verdict for the run.
    #[cfg(test)]
    async fn run_change(
        &self,
        attempt_id: &str,
        change: PreparedChange,
        deadlines: ChangeDeadlines,
    ) -> ChangeConfigResult {
        self.admit_unclaimed(attempt_id, super::authority::CutIn::Apply);
        self.inner.lock().claim_in_flight();
        let result = self.apply_change(attempt_id, change, deadlines, None).await;
        let mut inner = self.inner.lock();
        inner.stop_ledger.change.release(attempt_id);
        inner.change_in_flight = false;
        result
    }

    /// Keep the last proven program for this Apply. Internal transitions
    /// deliberately never replace the operator's known-good snapshot.
    fn rollback_target(
        &self,
        route: Option<&recovery::Route>,
    ) -> Option<super::change_policy::KnownGoodTarget> {
        let Some(route) = route else {
            // Without a camera route, this is the last chance to prove Start
            // before teardown discards its candidate. The tick may not have run.
            self.confirm_live_candidate();
            return self.known_good.lock().confirmed_target();
        };
        // A camera can prove itself after the promotion check in require_camera_rollback.
        // In that case there is no saved target to reuse. Keep the live route for this Apply.
        let confirmed = self.known_good.lock().confirmed_target();
        if route.unconfirmed {
            return confirmed;
        }
        let previous = route.goes_back_to();
        let inner = self.inner.lock();
        if inner.adapted_backup().is_none()
            && confirmed
                .as_ref()
                .is_some_and(|good| good.params == previous)
        {
            return confirmed;
        }
        let bound_audio = inner.intent.bound_audio.clone();
        drop(inner);
        Some(super::change_policy::KnownGoodTarget {
            mode_owner: route.mode_owner(&previous),
            input_identity: self.capture_input_identity(&previous),
            params: previous,
            bound_audio,
        })
    }

    async fn apply_change(
        &self,
        attempt_id: &str,
        change: PreparedChange,
        deadlines: ChangeDeadlines,
        route: Option<&recovery::Route>,
    ) -> ChangeConfigResult {
        let PreparedChange {
            mut intended,
            mut projection,
            claimed,
        } = change;
        // Resolved BEFORE the teardown, while the outgoing session's device is
        // still identifiable: after the teardown the leg is gone and with it the
        // only record of which physical unit was being held.
        let mut previous = self.rollback_target(route);
        if let (Some(session), Some(good)) = (self.inner.lock().session.as_ref(), previous.as_mut())
        {
            if !route.is_some_and(|r| r.unconfirmed) {
                session.remember_running_cameras(&mut good.params);
            }
        }
        let mut barrier = self.pending_mode_barrier(&projection);
        let had_camera = self.inner.lock().session.as_ref().is_some_and(shows_camera);
        if let Some(stopped) = self.change_stopped(attempt_id) {
            return stopped;
        }
        if self.teardown_for_change(deadlines).await.is_err() {
            return self
                .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                .await;
        }
        if let Some(stopped) = self.change_stopped(attempt_id) {
            return stopped;
        }
        // The old session is retired, so this is all that was changed on it live.
        let retired = {
            let mut inner = self.inner.lock();
            inner.rebuild.mode_owner = route.and_then(|r| r.mode_owner(&projection));
            let planned = projection.input_id.clone();
            for params in [&mut intended, &mut projection] {
                inner.intent.carry_live(claimed.as_ref(), params);
            }
            barrier = barrier.filter(|_| projection.input_id == planned);
            inner.intent.live_snapshot()
        };
        // The libuvc hold is released only now that the teardown is complete. The
        // node returns asynchronously and possibly renumbered, so the incoming
        // v4l2 leg must not open ANYTHING until the device is proven back.
        if let Some(identity) = barrier {
            let outcome = self
                .await_change_barrier(attempt_id, &identity, projection.input_id.as_deref())
                .await;
            if let Some(stopped) = self.change_stopped(attempt_id) {
                return stopped;
            }
            match outcome {
                BarrierOutcome::Resolved { node } => {
                    let input_id = self.follow_camera(
                        &identity,
                        projection.input_id.as_deref(),
                        node,
                        previous.as_mut(),
                    );
                    if intended.input_id.is_some() && intended.input_id == projection.input_id {
                        intended.input_id = Some(input_id.clone());
                    }
                    projection.input_id = Some(input_id);
                }
                BarrierOutcome::Timeout => {
                    return self
                        .rollback(
                            attempt_id,
                            REASON_MODE_BARRIER_TIMEOUT,
                            deadlines,
                            previous,
                            route,
                        )
                        .await;
                }
                BarrierOutcome::IdentityChanged => {
                    return self
                        .rollback(
                            attempt_id,
                            REASON_MODE_BARRIER_IDENTITY,
                            deadlines,
                            previous,
                            route,
                        )
                        .await;
                }
            }
        }
        if super::output_size::needs_picture(&projection) {
            if let Err(error) = self
                .measure_released(
                    &mut projection,
                    super::lifecycle::Launch::Apply,
                    std::time::Instant::now(),
                )
                .await
            {
                let cause = picture::reason(error);
                return self
                    .rollback(attempt_id, &cause, deadlines, previous, route)
                    .await;
            }
            intended.locked_size.clone_from(&projection.locked_size);
            if let Some(route) = route {
                if let Err(error) = route.limit_backup(&mut projection) {
                    return self
                        .rollback(
                            attempt_id,
                            &error.to_string(),
                            deadlines,
                            previous,
                            Some(route),
                        )
                        .await;
                }
            }
        }
        let binding = self.inner.lock().intent.bound_audio.clone();
        let applied = Terminal {
            locked_size: intended.locked_size.clone(),
            phase: ConfigChangePhase::Applied,
            reason: None,
        };
        let preview = self.preview_leg.capture_geometry();
        let geometry = super::session::resolve_overrides(&projection);
        match self
            .start_and_gate(
                attempt_id,
                projection.clone(),
                binding.clone(),
                deadlines,
                had_camera,
                |inner, outcome| {
                    if outcome == Outcome::Live {
                        return Some(self.unconfirmed_live(inner, attempt_id, route, "candidate"));
                    }
                    // The irrevocable point: only infallible swaps follow it.
                    if let Err(decided) = inner
                        .stop_ledger
                        .change
                        .reserve_install(attempt_id, applied.clone())
                    {
                        return Some(self.finish_change(inner, attempt_id, decided));
                    }
                    // What the operator changed on the candidate while it was proving itself.
                    inner.intent.carry_live(retired.as_ref(), &mut intended);
                    super::intent::copy_live_controls(&intended, &mut projection);
                    let mut target = super::change_policy::KnownGoodTarget {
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
                    inner.intent.unconfirmed = false;
                    if let Ok(geometry) = geometry {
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
                    } else {
                        inner.settle_change(intended, &projection);
                    }

                    inner.report_suspension();
                    inner.settle_claimed();
                    self.announce_owed_locked(inner);
                    None
                },
            )
            .await
        {
            Ok(Some(result)) => result,
            Ok(None) => {
                if let Err(error) = tokio::task::spawn_blocking(move || preview.persist()).await {
                    cerastream_core::jlog!(Error, "preview persistence worker: {error}");
                }
                self.finish_change(&mut self.inner.lock(), attempt_id, applied)
            }
            Err(reason) => {
                self.rollback(attempt_id, &reason, deadlines, previous, route)
                    .await
            }
        }
    }

    /// The single rollback attempt. Keep an unconfirmed live restoration
    /// on air, but never call it Reverted or start a second rollback.
    async fn rollback(
        &self,
        attempt_id: &str,
        cause: &str,
        deadlines: ChangeDeadlines,
        mut previous: Option<super::change_policy::KnownGoodTarget>,
        route: Option<&recovery::Route>,
    ) -> ChangeConfigResult {
        if let Some(stopped) = self.change_stopped(attempt_id) {
            return stopped;
        }
        // The refused graph can hold, through libuvc, the node the old one opens.
        let proven_pick = previous
            .as_ref()
            .and_then(|good| good.params.input_id.clone());
        let barrier = previous.as_ref().and_then(|good| {
            let identity = self.pending_mode_barrier(&good.params)?;
            Some((identity, good.params.input_id.clone()))
        });
        let Ok(teardown_end) = self.teardown_for_change(deadlines).await else {
            return self
                .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                .await;
        };
        if let Some(stopped) = self.change_stopped(attempt_id) {
            return stopped;
        }
        let until = std::time::Instant::now()
            + std::time::Duration::from_millis(deadlines.start_bound_ms());
        if let Some((identity, input_id)) = barrier {
            let outcome = self
                .await_change_barrier(attempt_id, &identity, input_id.as_deref())
                .await;
            if let Some(stopped) = self.change_stopped(attempt_id) {
                return stopped;
            }
            // Without the node the old graph's own open fails, and says why.
            if let BarrierOutcome::Resolved { node } = outcome {
                self.follow_camera(&identity, input_id.as_deref(), node, previous.as_mut());
            }
        }
        let Some(mut good) = previous else {
            return self
                .terminal_idle(
                    attempt_id,
                    &format!("{cause}; {REASON_NO_KNOWN_GOOD}"),
                    Some(teardown_end),
                )
                .await;
        };
        let backing_up = route.is_some_and(|r| r.is_recovering());
        let (retired, same_binding) = {
            let mut inner = self.inner.lock();
            inner.rebuild.mode_owner = good
                .mode_owner
                .clone()
                .or_else(|| route.and_then(|r| r.mode_owner(&good.params)));
            let current = &inner.intent.bound_audio;
            let same = match (current, &good.bound_audio) {
                (Some(current), Some(previous)) => Arc::ptr_eq(current, previous),
                (None, None) => true,
                _ => false,
            };
            if current.is_some() && good.bound_audio.is_none() {
                // An implicit rollback may restore quiet/embedded audio, not authorize
                // an ordinary local open in a stream that required proof.
                good.bound_audio = Some(Arc::new(super::mic_routes::BoundAudio::no_local()));
            }
            if let Some(intended) = inner.intent.intended.as_ref() {
                // The failed candidate never installed its intent. Restore the
                // proven graph with the tuning that really took effect live.
                super::intent::copy_live_controls(intended, &mut good.params);
                // A live switch away from the proven camera stays on air, and that
                // picture keeps the sound it had live, under the same authorization.
                // A backup kept on air during recovery keeps the restored sound.
                let pick = inner
                    .rebuild
                    .followed
                    .as_ref()
                    .or(intended.input_id.as_ref())
                    .filter(|_| !backing_up);
                if same && pick.is_some_and(|pick| good.params.input_id.as_ref() != Some(pick)) {
                    copy_bindings(intended, &mut good.params);
                }
            }
            (inner.intent.intended.clone(), same)
        };
        // The proven settings come back as the stream they were: their camera is never refused.
        {
            let mut inner = self.inner.lock();
            inner.rebuild.restoring = true;
            inner.rebuild.rollback_until = Some(until);
            inner.rebuild.backing_up = backing_up;
            inner.rebuild.stands_in = backing_up;
        }
        let restored = self
            .start_and_gate(
                attempt_id,
                good.params.clone(),
                good.bound_audio.clone(),
                deadlines,
                false,
                |inner, outcome| {
                    if outcome == Outcome::Live {
                        return self.unconfirmed_live(inner, attempt_id, route, cause);
                    }
                    let reverted = Terminal {
                        locked_size: retired
                            .as_ref()
                            .and_then(|p| p.locked_size.clone())
                            .or_else(|| good.params.locked_size.clone()),
                        phase: ConfigChangePhase::Reverted,
                        reason: Some(cause.to_string()),
                    };
                    {
                        // The irrevocable point: only infallible swaps follow it.
                        if let Err(decided) = inner
                            .stop_ledger
                            .change
                            .reserve_install(attempt_id, reverted.clone())
                        {
                            return self.finish_change(inner, attempt_id, decided);
                        }
                        if let Some(intended) = inner.intent.intended.as_ref() {
                            super::intent::copy_live_controls(intended, &mut good.params);
                        }
                        if let Some(running) = inner.current_params.as_mut() {
                            running.failover_rate_policy = good.params.failover_rate_policy;
                        }
                        inner.intent.unconfirmed = false;
                        let mut witnessed = good.clone();
                        if let Some(session) = inner.session.as_ref() {
                            witnessed.witness(session);
                        }
                        self.known_good.lock().confirm(witnessed);
                        inner.intent.bound_audio.clone_from(&good.bound_audio);
                        if let Some(intended) = inner.intent.intended.as_mut() {
                            // Unless the operator switched it while the restore proved itself.
                            // A live switch away from the proven camera is kept: the restore
                            // put that pick back on air, and only follows a renumbered one.
                            let as_retired =
                                retired.is_some_and(|r| r.input_id == intended.input_id);
                            let followed = inner.rebuild.followed.as_ref();
                            let proven_camera = intended.input_id == proven_pick
                                || followed
                                    .is_some_and(|id| good.params.input_id.as_ref() == Some(id));
                            if !backing_up
                                && intended.input_id.is_some()
                                && as_retired
                                && proven_camera
                            {
                                intended.input_id = good.params.input_id.clone();
                            }
                            // The picture put back goes with the sound the restored session
                            // runs, not with what was bound for the other picture.
                            if let Some(running) = inner.current_params.as_ref() {
                                if same_binding {
                                    copy_bindings(running, intended);
                                } else {
                                    intended.audio.clone_from(&running.audio);
                                }
                            }
                        }
                        inner.intent.projection_diverged = inner
                            .intent
                            .intended
                            .as_ref()
                            .is_some_and(|intended| intended != &good.params);
                        if let Some(route) = route {
                            route.settle(inner, None);
                        }
                        let adapted = inner.intent.suspension;
                        if inner.rebuild.stood_in {
                            inner.settle_deviation(Some(TransitionKind::Suspend), self.now_ms());
                        } else if !adapted.is_some_and(|own| own.kind == TransitionKind::Adapt)
                            && inner.suspended_pick().is_none_or(|own| own.is_back())
                        {
                            // Its camera was back, so the whole stream is.
                            inner.settle_deviation(None, 0);
                        }
                        inner.report_suspension();
                        inner.settle_claimed();
                        self.finish_change(inner, attempt_id, reverted)
                    }
                },
            )
            .await;
        {
            let mut inner = self.inner.lock();
            inner.rebuild.restoring = false;
            inner.rebuild.rollback_until = None;
        }
        match restored {
            Ok(result) => result,
            Err(rollback_cause) => {
                if let Some(stopped) = self.change_stopped(attempt_id) {
                    return stopped;
                }
                if rollback_cause == REASON_TEARDOWN_TIMEOUT {
                    return self
                        .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                        .await;
                }
                let Ok(teardown_end) = self.teardown_for_change(deadlines).await else {
                    return self
                        .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                        .await;
                };
                self.terminal_idle(
                    attempt_id,
                    &format!("{cause}; rollback: {rollback_cause}"),
                    Some(teardown_end),
                )
                .await
            }
        }
    }

    /// The Apply's READY trial (r18 B5 site 1): admitted only while its verdict
    /// is open, and registered with the live graph's teardown until the probe
    /// is back at NULL.
    pub(in crate::engine) fn admit_change_trial(
        &self,
        attempt: &str,
    ) -> Result<super::audio_mix::Opening, EngineError> {
        #[cfg(test)]
        super::composition::reach_ready_trial(self);
        let inner = self.inner.lock();
        if !inner.stop_ledger.change.is_open(attempt) {
            return Err(EngineError::NotStreaming);
        }
        inner
            .session
            .as_ref()
            .and_then(|session| session.native.steps().open())
            .ok_or(EngineError::NotStreaming)
    }

    /// Bind the selected device while its discovery/held record still names it.
    pub(super) fn capture_input_identity(&self, params: &StartParams) -> Option<UsbIdentity> {
        let intent = super::capture::capture_intent_from_pipeline(&params.pipeline).ok()?;
        if matches!(intent, CaptureIntent::TestPattern) || network_leg(intent).is_some() {
            return None;
        }
        let (selected, held) = {
            let inner = self.inner.lock();
            let selected = params
                .input_id
                .clone()
                .or_else(|| inner.session.as_ref().map(|session| session.active.clone()))?;
            let held = inner.session.as_ref().and_then(|session| {
                session
                    .held_devices()
                    .into_iter()
                    .find(|device| device.id == selected)
            });
            (selected, held)
        };
        let listed = || {
            let mut cameras = self.present_devices().into_iter();
            cameras.find(|camera| camera.id == selected)
        };
        let device = held.or_else(listed)?;
        usb_identity_of(&device)
    }

    /// Release the live session under the teardown deadline. Mirrors `stop`'s
    /// ordered unwind but publishes NO `Stopping`/`Idle` status: mid-transaction the
    /// stream is being REPLACED, not stopped, and a status flash would make every
    /// consumer render a stop that never happened.
    async fn teardown_for_change(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<Instant, TeardownTimeout> {
        let due = std::time::Instant::now() + deadlines.teardown();
        let deadline = self.inner.lock().rebuild.limit(due).into();
        self.known_good.lock().forget_candidate();
        #[cfg(test)]
        if self
            .test_change_io
            .lock()
            .as_ref()
            .is_some_and(|io| !io.retire)
        {
            let mut inner = self.inner.lock();
            inner.current_params = None;
            let step = inner.holding_step();
            self.project(&mut inner, StreamState::Idle, step);
            return Ok(deadline);
        }
        self.retire_session();
        self.teardown_until(deadline).await?;
        Ok(deadline)
    }

    /// Build → connect → PLAYING through the SAME proven start path (device
    /// handoff, audio-meter lease, control threads), then hold the result against
    /// the outcome gate. With `needs_camera`, a result with no camera playing fails.
    async fn start_and_gate<T>(
        &self,
        attempt: &str,
        params: StartParams,
        binding: Option<Arc<super::mic_routes::BoundAudio>>,
        deadlines: ChangeDeadlines,
        needs_camera: bool,
        decide: impl FnOnce(&mut Inner, Outcome) -> T,
    ) -> Result<T, String> {
        #[cfg(test)]
        {
            let io = self.test_change_io.lock().clone();
            if let Some(io) = io {
                (io.start)(self, &params)?;
                return Ok(decide(&mut self.inner.lock(), Outcome::Proven));
            }
        }
        let origin = super::capture_resilience::StartOrigin::Operator;
        let mut decide = Some(decide);
        let mut finish = |inner: &mut Inner, outcome| {
            decide
                .take()
                .map(|install| install(inner, outcome))
                .ok_or_else(|| super::change_policy::REASON_SESSION_VANISHED.to_string())
        };
        let first = self
            .start_locked(params.clone(), origin, binding.clone())
            .await;
        let (reason, loss) = match first {
            Ok(_) => match self
                .program_outcome(Some(attempt), deadlines, needs_camera, &mut finish)
                .await
            {
                Ok(result) => return result,
                Err(reason) => {
                    let inner = self.inner.lock();
                    let loss = inner
                        .session
                        .as_ref()
                        .and_then(Session::rollback_camera_error);
                    (reason, loss)
                }
            },
            Err(error) if self.retirement_deadline().is_some() => (error.to_string(), Some(error)),
            Err(error) => return Err(error.to_string()),
        };
        // A loss at open and one before picture confirmation spend the same
        // single replacement. Never replay the refused change or a failed stand-in.
        let Some(error @ EngineError::CaptureUnavailable { .. }) = loss else {
            return Err(reason);
        };
        let until = {
            let inner = self.inner.lock();
            inner
                .rebuild
                .rollback_until
                .filter(|_| !inner.rebuild.stood_in && inner.stop_ledger.change.is_open(attempt))
        };
        let Some(until) = until else {
            return Err(reason);
        };
        let replacement = self
            .stand_in_for_rollback(&params, Some(&error))
            .unwrap_or(params);
        self.teardown_for_change(deadlines)
            .await
            .map_err(|_| REASON_TEARDOWN_TIMEOUT.to_string())?;
        if std::time::Instant::now() >= until {
            return Err(reason);
        }
        self.start_locked(replacement, origin, binding)
            .await
            .map_err(|e| e.to_string())?;
        self.program_outcome(Some(attempt), deadlines, needs_camera, finish)
            .await?
    }

    /// Test seam: hold a verdict for a change driven without `change-config`'s
    /// claim, admitted as the claim section admits one; a Stop that already cut
    /// into the identity decides it `stopped` before anything runs.
    #[cfg(test)]
    pub(in crate::engine) fn admit_unclaimed(&self, attempt: &str, path: super::authority::CutIn) {
        let mut inner = self.inner.lock();
        let stream = inner.current_stream().map(|(stream, _)| stream);
        assert!(
            inner.stop_ledger.change.admit(attempt, stream, path, false),
            "another change holds the verdict"
        );
        if inner.stop_cuts_in(path) {
            inner
                .stop_ledger
                .change
                .decide(attempt, Terminal::stopped());
        }
    }

    /// Test seam: claim a change as `change-config`'s claim section does, with
    /// `applying` out, and return the RPC's handle on its claim.
    #[cfg(test)]
    pub(in crate::engine) fn test_claim_change(
        &self,
        attempt: &str,
        path: super::authority::CutIn,
    ) -> Arc<ChangeClaim> {
        let mut inner = self.inner.lock();
        let stream = inner.current_stream().map(|(stream, _)| stream);
        assert!(inner.stop_ledger.change.admit(attempt, stream, path, false));
        assert!(inner.stop_ledger.change.mark_applying(attempt));
        inner.claim_in_flight();
        Arc::new(ChangeClaim {
            inner: Arc::clone(&self.inner),
            bus: Arc::clone(&self.bus),
            attempt: std::sync::OnceLock::from(attempt.to_string()),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_change_deadlines(&self, deadlines: ChangeDeadlines) {
        *self.change_deadlines.lock() = deadlines;
    }

    #[cfg(test)]
    pub(crate) fn known_good_confirmed(&self) -> Option<StartParams> {
        self.known_good.lock().confirmed()
    }

    #[cfg(test)]
    pub(crate) fn force_known_good(&self, params: StartParams) {
        let input_identity = self.capture_input_identity(&params);
        let mut known_good = self.known_good.lock();
        known_good.propose(params, input_identity);
        known_good.confirm_candidate();
    }
}
