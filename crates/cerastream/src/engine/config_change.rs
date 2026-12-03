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
//!                                                   engine → Idle
//! ```
//!
//! Four properties are load-bearing, and each has a named test:
//!
//! 1. **The outcome gate is not "PLAYING".** A GStreamer pipeline reaches PLAYING
//!    long before anyone knows whether the capture device honours the requested
//!    mode; a camera asked for a format it cannot produce sits in PLAYING emitting
//!    nothing. `applied`/`reverted` are published only after the session PRODUCES
//!    frames — see [`super::change_policy::GateSample`].
//! 2. **No blind rollback.** The rollback target is a config that satisfied that
//!    same gate this process lifetime. With no such config, a failure goes STRAIGHT
//!    to `rollback_failed` — restarting against never-proven params would just be a
//!    second guess dressed up as a recovery.
//! 3. **Exactly ONE rollback attempt.** If the restore also fails, the engine goes
//!    Idle and says so. A retry loop would hold the capture device hostage for an
//!    unbounded time and destroy the worst-case bound.
//! 4. **Every phase is bounded**, so the whole transaction has a worst-case bound
//!    the CeraUI-side orchestrator sizes its own timeout from — see
//!    [`super::change_policy::ChangeDeadlines`].

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::time::Instant;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    ChangeConfigParams, ChangeConfigResult, ConfigChangePhase, StartParams, StreamState,
    REASON_TEARDOWN_TIMEOUT,
};

use cerastream_core::sources::mode_barrier::{
    REASON_MODE_BARRIER_IDENTITY, REASON_MODE_BARRIER_TIMEOUT,
};
use cerastream_core::sources::{BarrierOutcome, DeviceKind, InputKind, UsbIdentity};

/// Whether a live capture-MODE switch needs the release → re-enumeration-barrier
/// transaction, and the bounded barrier that proves the node came back.
pub(crate) mod mode_switch;

use super::audio_mix::rebind::copy_bindings;
use super::capture::{
    network_leg, requested_capture_mode, resolve_input_kind_in_mode, CaptureIntent,
};
use super::change_policy::{
    merge_delta, ChangeDeadlines, REASON_GATE_TIMEOUT, REASON_NO_KNOWN_GOOD,
    REASON_SESSION_VANISHED,
};
use super::devices::CaptureFamily;
use super::session::resolve_session_encode;
use super::teardown::TeardownTimeout;
use super::{Engine, Inner, Session};
use mode_switch::{await_mode_switch_node, plan_mode_switch, usb_identity_of, ModeSwitchPlan};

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
    claimed: Option<StartParams>,
}

/// How often the outcome gate re-samples the session.
const GATE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Releases the in-flight claim on EVERY exit path, including a panic — a stuck
/// claim would refuse every future `change-config` for the life of the process.
struct ChangeClaim {
    inner: Arc<Mutex<Inner>>,
    bus: Arc<std::sync::OnceLock<cerastream_ipc::EventBus>>,
}

impl Drop for ChangeClaim {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        inner.change_in_flight = false;
        super::authority::publish_authority(&self.bus, &inner);
    }
}

impl Engine {
    pub(crate) async fn change_config_impl(
        &self,
        delta: ChangeConfigParams,
    ) -> Result<ChangeConfigResult, EngineError> {
        if delta.is_empty() {
            return Err(EngineError::ParamsInvalid(
                "change-config requires at least one field to change".to_string(),
            ));
        }
        // Claim the transaction BEFORE reaching for the lifecycle mutex. Queueing a
        // second change behind the first would double the worst-case bound the
        // orchestrator sizes on, so a concurrent change is refused, not delayed.
        let (attempt_id, base, claimed, generation) = {
            let mut inner = self.inner.lock();
            if inner.change_in_flight {
                return Err(EngineError::AlreadyStreaming);
            }
            if inner.session.is_none() || inner.state != StreamState::Streaming {
                return Err(EngineError::NotStreaming);
            }
            let Some(running) = inner.current_params.as_ref() else {
                return Err(EngineError::NotStreaming);
            };
            let base = inner.intent.merge_base(running);
            inner.change_counter += 1;
            inner.change_in_flight = true;
            self.publish_authority(&inner);
            (
                format!("cc-{}", inner.change_counter),
                base,
                inner.intent.intended.clone(),
                inner.counter,
            )
        };
        let _claim = ChangeClaim {
            inner: Arc::clone(&self.inner),
            bus: Arc::clone(&self.bus),
        };

        let merged = merge_delta(&base, &delta);
        let suspension = self.inner.lock().intent.suspension;
        let projection = super::intent::project(&merged, suspension);
        // Prevention first (the rollback is only the backstop): an unrealizable
        // request is refused with the stream STILL RUNNING and no `config-change`
        // event published at all, so a typo never costs a restart.
        resolve_session_encode(self.platform, &projection)?;
        let live_composition =
            suspension.is_none() && delta.is_composition_only() && base.composition.is_some();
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
        self.resolve_composition(primary_input_id.as_deref(), projection.composition.as_ref())?;

        let deadlines = *self.change_deadlines.lock();
        let _lifecycle = self.lifecycle.lock().await;
        self.lifecycle_jobs.check_open()?;
        // A `stop` may have won the lifecycle race while we waited for it.
        {
            let inner = self.inner.lock();
            if inner.session.is_none()
                || inner.state != StreamState::Streaming
                || inner.counter != generation
            {
                return Err(EngineError::NotStreaming);
            }
        }
        self.publish(Event::config_change(
            &attempt_id,
            ConfigChangePhase::Applying,
            None,
        ));
        if live_composition {
            if let Some(Some(composition)) = delta.composition {
                let result =
                    self.run_live_composition_change(&attempt_id, projection.clone(), composition);
                if result.phase == ConfigChangePhase::Applied {
                    self.inner.lock().failover_rate_policy =
                        merged.failover_rate_policy.unwrap_or_default();
                    self.inner.lock().intent.set_intended(merged, &projection);
                }
                return Ok(result);
            }
        }
        let result = self
            .run_change(
                &attempt_id,
                PreparedChange {
                    intended: merged,
                    projection,
                    claimed,
                },
                deadlines,
            )
            .await;
        Ok(result)
    }

    pub(crate) fn run_live_composition_change(
        &self,
        attempt_id: &str,
        merged: StartParams,
        composition: cerastream_ipc::messages::CompositionConfig,
    ) -> ChangeConfigResult {
        match self.apply_live_composition(composition, &merged) {
            Ok(()) => {
                if let Some(current) = self.inner.lock().current_params.as_mut() {
                    *current = merged;
                }
                self.publish(Event::config_change(
                    attempt_id,
                    ConfigChangePhase::Applied,
                    None,
                ));
                ChangeConfigResult {
                    attempt_id: attempt_id.to_string(),
                    phase: ConfigChangePhase::Applied,
                    state: StreamState::Streaming,
                    reason: None,
                }
            }
            Err(error) => {
                let reason = error.to_string();
                self.publish(Event::config_change(
                    attempt_id,
                    ConfigChangePhase::Reverted,
                    Some(reason.clone()),
                ));
                ChangeConfigResult {
                    attempt_id: attempt_id.to_string(),
                    phase: ConfigChangePhase::Reverted,
                    state: StreamState::Streaming,
                    reason: Some(reason),
                }
            }
        }
    }

    async fn run_change(
        &self,
        attempt_id: &str,
        change: PreparedChange,
        deadlines: ChangeDeadlines,
    ) -> ChangeConfigResult {
        let PreparedChange {
            mut intended,
            mut projection,
            claimed,
        } = change;
        // Resolved BEFORE the teardown, while the outgoing session's device is
        // still identifiable: after the teardown the leg is gone and with it the
        // only record of which physical unit was being held.
        let mut barrier = self.pending_mode_barrier(&projection);
        if self.teardown_for_change(deadlines).await.is_err() {
            return self
                .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                .await;
        }
        // The old session is retired, so this is all that was changed on it live.
        let retired = {
            let inner = self.inner.lock();
            let planned = projection.input_id.clone();
            for params in [&mut intended, &mut projection] {
                inner.intent.carry_live(claimed.as_ref(), params);
            }
            barrier = barrier.filter(|_| projection.input_id == planned);
            inner.intent.intended.clone()
        };
        // The libuvc hold is released only now that the teardown is complete. The
        // node returns asynchronously and possibly renumbered, so the incoming
        // v4l2 leg must not open ANYTHING until the device is proven back.
        if let Some(identity) = barrier {
            let outcome = self.await_change_barrier(identity.clone()).await;
            match outcome {
                BarrierOutcome::Resolved { node } => {
                    // Use discovery's node -> id owner; never alias the stale path.
                    let input_id = cerastream_core::sources::DiscoveredDevice::new(
                        DeviceKind::Video,
                        "",
                        Some(node),
                        None,
                    )
                    .id;
                    self.known_good
                        .lock()
                        .relocate_confirmed_input(&identity, &input_id);
                    if intended.input_id.is_some() && intended.input_id == projection.input_id {
                        intended.input_id = Some(input_id.clone());
                    }
                    projection.input_id = Some(input_id);
                }
                BarrierOutcome::Timeout => {
                    return self
                        .rollback(attempt_id, REASON_MODE_BARRIER_TIMEOUT, deadlines)
                        .await;
                }
                BarrierOutcome::IdentityChanged => {
                    return self
                        .rollback(attempt_id, REASON_MODE_BARRIER_IDENTITY, deadlines)
                        .await;
                }
            }
        }
        let binding = self.inner.lock().intent.bound_audio.clone();
        match self
            .start_and_gate(&projection, binding.clone(), deadlines)
            .await
        {
            Ok(()) => {
                let input_identity = self.capture_input_identity(&projection);
                self.known_good
                    .lock()
                    .confirm(super::change_policy::KnownGoodTarget {
                        params: projection.clone(),
                        input_identity,
                        bound_audio: binding,
                    });
                {
                    let mut inner = self.inner.lock();
                    inner.failover_rate_policy = intended.failover_rate_policy.unwrap_or_default();
                    // What the operator changed on the candidate while it was proving itself.
                    inner.intent.carry_live(retired.as_ref(), &mut intended);
                    inner.intent.set_intended(intended, &projection);
                    inner.settled_encode_generation = inner.counter;
                }
                self.publish(Event::config_change(
                    attempt_id,
                    ConfigChangePhase::Applied,
                    None,
                ));
                ChangeConfigResult {
                    attempt_id: attempt_id.to_string(),
                    phase: ConfigChangePhase::Applied,
                    state: StreamState::Streaming,
                    reason: None,
                }
            }
            Err(reason) => self.rollback(attempt_id, &reason, deadlines).await,
        }
    }

    /// The single rollback attempt. Never a loop: if the restore also fails the
    /// engine goes Idle and reports it, because a stopped stream the operator can
    /// see is better than an unbounded fight for the capture device.
    async fn rollback(
        &self,
        attempt_id: &str,
        cause: &str,
        deadlines: ChangeDeadlines,
    ) -> ChangeConfigResult {
        let Ok(teardown_end) = self.teardown_for_change(deadlines).await else {
            return self
                .terminal_idle(attempt_id, REASON_TEARDOWN_TIMEOUT, None)
                .await;
        };
        let confirmed = self.known_good.lock().confirmed_target();
        let Some(mut good) = confirmed else {
            return self
                .terminal_idle(
                    attempt_id,
                    &format!("{cause}; {REASON_NO_KNOWN_GOOD}"),
                    Some(teardown_end),
                )
                .await;
        };
        let (retired, same_binding) = {
            let inner = self.inner.lock();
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
            (inner.intent.intended.clone(), same)
        };
        match self
            .start_and_gate(&good.params, good.bound_audio.clone(), deadlines)
            .await
        {
            Ok(()) => {
                self.known_good.lock().confirm(good.clone());
                {
                    let mut inner = self.inner.lock();
                    let inner = &mut *inner;
                    inner.intent.bound_audio.clone_from(&good.bound_audio);
                    if let Some(intended) = inner.intent.intended.as_mut() {
                        // Unless the operator switched it while the restore proved itself.
                        let as_retired = retired.is_some_and(|r| r.input_id == intended.input_id);
                        if intended.input_id.is_some() && as_retired {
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
                    inner.settled_encode_generation = inner.counter;
                }
                let reason = cause.to_string();
                self.publish(Event::config_change(
                    attempt_id,
                    ConfigChangePhase::Reverted,
                    Some(reason.clone()),
                ));
                ChangeConfigResult {
                    attempt_id: attempt_id.to_string(),
                    phase: ConfigChangePhase::Reverted,
                    state: StreamState::Streaming,
                    reason: Some(reason),
                }
            }
            Err(rollback_cause) => {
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

    /// The re-enumeration barrier this change needs, resolved against the LIVE
    /// session, or `None` when the ordinary teardown → rebuild path is safe.
    ///
    /// Returns the held destination's stable USB identity, including when its
    /// node has vanished from the registry. Wire omission/null is not ownership.
    fn pending_mode_barrier(&self, merged: &StartParams) -> Option<UsbIdentity> {
        #[cfg(test)]
        if let Some(io) = self.test_change_io.lock().as_ref() {
            return io.barrier.clone();
        }
        let resolved = resolve_session_encode(self.platform, merged).ok()?;
        if matches!(resolved.intent, CaptureIntent::TestPattern)
            || network_leg(resolved.intent).is_some()
        {
            return None;
        }
        let mut devices = self.present_devices();
        devices.retain(|device| device.kind == DeviceKind::Video);
        devices.sort_by(|left, right| left.id.cmp(&right.id));
        let selected = merged
            .input_id
            .as_deref()
            .or_else(|| devices.first().map(|d| d.id.as_str()))?;
        let device = devices.iter().find(|device| device.id == selected)?;
        let held = self.inner.lock().session.as_ref()?.held_devices();
        if !held.iter().any(|held| held.id == selected) {
            return None;
        }
        let kind = resolve_input_kind_in_mode(
            resolved.intent,
            device,
            &resolved.overrides,
            resolved.video,
            requested_capture_mode(merged.input_mode).ok()?,
        )
        .ok()?;
        let to = match kind {
            InputKind::UvcH264 { .. } => CaptureFamily::UvcH264,
            InputKind::UvcH265 { .. } => CaptureFamily::UvcH265,
            InputKind::Mjpeg { .. } => CaptureFamily::Mjpeg,
            InputKind::HdmiV4l2 { .. } | InputKind::Camlink { .. } => CaptureFamily::Raw,
            InputKind::RtmpLocalhost
            | InputKind::SrtIngest { .. }
            | InputKind::TestPattern { .. }
            | InputKind::Audio { .. } => return None,
        };
        // A held-device receipt proves libuvc ownership; both libuvc families
        // have the same release policy, independent of the outgoing wire mode.
        if plan_mode_switch(Some(CaptureFamily::UvcH264), Some(to))
            != ModeSwitchPlan::ReleaseThenBarrier
        {
            return None;
        }
        usb_identity_of(device)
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
        let device = held.or_else(|| self.device_registry_guard().get(&selected).cloned())?;
        usb_identity_of(&device)
    }

    async fn await_change_barrier(&self, identity: UsbIdentity) -> BarrierOutcome {
        #[cfg(test)]
        if let Some(io) = self.test_change_io.lock().as_ref() {
            return io.outcome.clone();
        }
        tokio::task::spawn_blocking(move || await_mode_switch_node(&identity))
            .await
            .unwrap_or(BarrierOutcome::Timeout)
    }

    /// Release the live session under the teardown deadline. Mirrors `stop`'s
    /// ordered unwind but publishes NO `Stopping`/`Idle` status: mid-transaction the
    /// stream is being REPLACED, not stopped, and a status flash would make every
    /// consumer render a stop that never happened.
    async fn teardown_for_change(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<Instant, TeardownTimeout> {
        let deadline = Instant::now() + deadlines.teardown();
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
            inner.state = StreamState::Idle;
            return Ok(deadline);
        }
        if self.inner.lock().session.is_some() {
            self.audio_meter_stream_stopping();
        }
        self.retire_session();
        self.teardown_until(deadline).await?;
        Ok(deadline)
    }

    /// Build → connect → PLAYING through the SAME proven start path (device
    /// handoff, audio-meter lease, control threads), then hold the result against
    /// the outcome gate.
    async fn start_and_gate(
        &self,
        params: &StartParams,
        binding: Option<Arc<super::mic_routes::BoundAudio>>,
        deadlines: ChangeDeadlines,
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            let io = self.test_change_io.lock().clone();
            if let Some(io) = io {
                return (io.start)(self, params);
            }
        }
        self.start_locked(
            params.clone(),
            super::capture_resilience::StartOrigin::Operator,
            binding,
        )
        .await
        .map_err(|e| e.to_string())?;
        self.await_gate(deadlines).await
    }

    /// Wait for the committed session to PROVE itself: PLAYING, frames actually
    /// advancing, and (when a transport is connected) at least one successful
    /// egress send.
    async fn await_gate(&self, deadlines: ChangeDeadlines) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + deadlines.gate();
        loop {
            let sample = self.inner.lock().session.as_ref().map(Session::gate_sample);
            match sample {
                None => return Err(REASON_SESSION_VANISHED.to_string()),
                Some(sample) if sample.satisfied() => return Ok(()),
                Some(_) => {}
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(REASON_GATE_TIMEOUT.to_string());
            }
            tokio::time::sleep_until(deadline.min(now + GATE_POLL)).await;
        }
    }

    /// Terminal escalation: publish `rollback_failed` FIRST (so a consumer — and
    /// todo 12's renderer — sees the honest cause before anything else reacts),
    /// then settle the engine on Idle. A stopped stream is the truthful state; a
    /// silent dead pipeline is not.
    async fn terminal_idle(
        &self,
        attempt_id: &str,
        reason: &str,
        deadline: Option<Instant>,
    ) -> ChangeConfigResult {
        {
            let mut inner = self.inner.lock();
            inner.session = None;
            inner.current_params = None;
            inner.state = StreamState::Idle;
        }
        let native_released = self.settle_terminal_audio(deadline).await;
        self.known_good.lock().forget_candidate();
        // Retirement owns preview release, including after a timeout. Idle is a
        // wire state, not evidence that capture/encoder ownership was released.
        if native_released {
            self.preview_leg.leave_session();
        }
        self.publish(Event::config_change(
            attempt_id,
            ConfigChangePhase::RollbackFailed,
            Some(reason.to_string()),
        ));
        let inner = self.inner.lock();
        self.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
        drop(inner);
        ChangeConfigResult {
            attempt_id: attempt_id.to_string(),
            phase: ConfigChangePhase::RollbackFailed,
            state: StreamState::Idle,
            reason: Some(reason.to_string()),
        }
    }

    /// Run-loop tick: promote a pending candidate once the LIVE session has
    /// satisfied the same outcome gate a config change uses.
    ///
    /// This is what gives a plain `start` a rollback target without making `start`
    /// itself block on the gate — the alternative would add the gate window to every
    /// start latency, for a value only `change-config` ever reads.
    pub fn known_good_tick(&self) {
        // Leave gate samples and candidate promotion on the same lifecycle turn.
        let Ok(_lifecycle) = self.lifecycle.try_lock() else {
            return;
        };
        if !self.known_good.lock().has_candidate() {
            return;
        }
        let satisfied = self
            .inner
            .lock()
            .session
            .as_ref()
            .is_some_and(|session| session.gate_sample().satisfied());
        if satisfied {
            self.known_good.lock().confirm_candidate();
        }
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
