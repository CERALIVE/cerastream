//! Program-session retirement ownership, independent of the RPC waiter's lifetime.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cerastream_core::config::AudioBackend;
use cerastream_core::preview::{LegControl, PreviewActivation, PreviewSourceFailure};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, StopCause, StopOutcome, StopSettlement, StreamEnd};
use cerastream_ipc::messages::StreamState;
use cerastream_ipc::start_attempt::StartAttemptId;
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::mic_routes::CaptureRelease;
use super::start_attempt::{AttemptOwner, LegacyStream, Settlement};
use super::teardown::TeardownTimeout;
use super::{Engine, Inner, Session, SharedPreviewLeg};

pub(super) struct SessionRetirement {
    task: JoinSet<Result<Option<AudioBackend>, RetirementFailure>>,
    failure: Option<RetirementFailure>,
    attempt: Option<Arc<AttemptOwner>>,
    /// A legacy identity this slot retired; it keeps the stream named until release.
    legacy: Option<LegacyStream>,
    /// This slot's stream end is already recorded.
    ended: bool,
    stop_pending: bool,
    restore_audio: bool,
    deadline: Instant,
    media: Option<super::authority::StopMedia>,
    native_released: Option<Arc<OnceLock<bool>>>,
    applied_backend: Option<AudioBackend>,
    idle_reload: Option<IdleReload>,
    runtime: tokio::runtime::Handle,
}

enum IdleReload {
    Pending {
        backend: AudioBackend,
        reply: oneshot::Sender<Result<(), EngineError>>,
    },
    Settling,
}

impl IdleReload {
    fn fail_request(&mut self, error: EngineError) {
        if let Self::Pending { reply, .. } = std::mem::replace(self, Self::Settling) {
            let _caller = reply.send(Err(error));
        }
    }
}

enum Unreleased {
    Session { _session: Box<Session> },
    Capture { _capture: Arc<CaptureRelease> },
}

enum RetirementFailure {
    Native {
        _held: Unreleased,
    },
    BackendApply {
        error: EngineError,
        agreement: Option<AudioBackend>,
    },
    Worker(tokio::task::JoinError),
}

impl SessionRetirement {
    pub(super) fn has_idle_reload(&self) -> bool {
        self.idle_reload.is_some()
    }

    fn can_retry_idle_reload(&self) -> bool {
        self.has_idle_reload()
            && matches!(self.failure, Some(RetirementFailure::BackendApply { .. }))
    }

    fn new(restore_audio: bool, deadline: Instant) -> Self {
        Self {
            task: JoinSet::new(),
            failure: None,
            attempt: None,
            legacy: None,
            ended: false,
            stop_pending: false,
            restore_audio,
            deadline,
            media: None,
            native_released: None,
            applied_backend: None,
            idle_reload: None,
            runtime: tokio::runtime::Handle::current(),
        }
    }

    fn apply_backend(
        &mut self,
        engine: &Engine,
        backend: AudioBackend,
        before_commit: impl Future<Output = ()> + Send + 'static,
    ) {
        let monitor = Arc::clone(&engine.audio_monitor);
        let meter = Arc::clone(&engine.audio_meter);
        #[cfg(test)]
        let passes = Arc::clone(&engine.restore_passes);
        self.task.spawn_on(
            async move {
                tokio::task::spawn_blocking(move || {
                    super::audio_backend::apply_audio_backend(&monitor, &meter, backend).map_err(
                        |error| {
                            let active = monitor.lock().active_backend();
                            let agreement = active
                                .filter(|backend| meter.lock().configured_backend() == *backend);
                            RetirementFailure::BackendApply { error, agreement }
                        },
                    )
                })
                .await
                .map_err(RetirementFailure::Worker)??;
                #[cfg(test)]
                passes.fetch_add(1, Ordering::SeqCst);
                before_commit.await;
                Ok(Some(backend))
            },
            &self.runtime,
        );
    }

    pub(super) fn track_attempt(&mut self, owner: Arc<AttemptOwner>) {
        *owner.settlement.lock() = if self.failure.is_some() {
            Settlement::Quarantined
        } else {
            Settlement::Retiring
        };
        self.attempt = Some(owner);
    }

    pub(super) fn attempt_owner(&self) -> Option<&Arc<AttemptOwner>> {
        self.attempt.as_ref()
    }

    pub(super) fn track_legacy(&mut self, legacy: LegacyStream) {
        self.legacy = Some(legacy);
    }

    pub(super) fn retained_legacy(&mut self) -> Option<&mut LegacyStream> {
        self.legacy.as_mut()
    }

    pub(super) fn retained_legacy_id(&self) -> Option<&StartAttemptId> {
        self.legacy.as_ref().map(|legacy| &legacy.id)
    }

    /// The stream this slot still holds, borrowed.
    pub(super) fn retained_id(&self) -> Option<&StartAttemptId> {
        self.attempt
            .as_ref()
            .map(|owner| &owner.id)
            .or_else(|| self.retained_legacy_id())
    }

    pub(super) fn failed(&self) -> bool {
        self.failure.is_some()
    }

    pub(super) fn cut_in_media(&self) {
        if let Some(media) = &self.media {
            media.close();
        }
    }

    /// The stream this slot still holds, if any.
    pub(super) fn retained_identity(&self) -> Option<(StartAttemptId, Option<StopCause>)> {
        if let Some(owner) = self.attempt.as_ref() {
            return Some((owner.id.clone(), owner.cause()));
        }
        self.legacy
            .as_ref()
            .map(|legacy| (legacy.id.clone(), legacy.cause()))
    }

    pub(super) fn record_cause(&mut self, cause: StopCause) {
        if let Some(owner) = self.attempt.as_ref() {
            owner.record_cause(cause);
        } else if let Some(legacy) = self.legacy.as_mut() {
            legacy.record_cause(cause);
        }
    }

    /// This slot's stream end, recorded once.
    fn end(&mut self, outcome: StopOutcome) -> Option<StreamEnd> {
        if self.ended {
            return None;
        }
        let end = self
            .attempt
            .as_ref()
            .map(|owner| owner.end(outcome))
            .or_else(|| self.legacy.as_mut().map(|legacy| legacy.end(outcome)))?;
        self.ended = true;
        Some(end)
    }

    fn take_stop_settlement(&mut self, outcome: StopOutcome) -> Option<StopSettlement> {
        if std::mem::take(&mut self.stop_pending) {
            self.attempt.as_ref().map(|owner| StopSettlement {
                attempt_id: owner.id.clone(),
                outcome,
            })
        } else {
            None
        }
    }

    fn poll(&mut self) -> bool {
        if self.failure.is_some() {
            return false;
        }
        let failure = match self.task.try_join_next() {
            Some(Ok(Ok(applied))) => {
                if let Some(applied) = applied {
                    self.applied_backend = Some(applied);
                }
                return self.task.is_empty();
            }
            Some(Ok(Err(failure))) => failure,
            Some(Err(error)) => RetirementFailure::Worker(error),
            None => return self.task.is_empty(),
        };
        if let Some(owner) = self.attempt.as_ref() {
            *owner.settlement.lock() = Settlement::Quarantined;
        }
        match &failure {
            RetirementFailure::Native { .. } => cerastream_core::jlog!(
                Error,
                "session retirement failed; capture remains fenced until service restart"
            ),
            RetirementFailure::BackendApply { error, .. } => {
                cerastream_core::jlog!(Error, "audio backend settlement apply failed: {error}")
            }
            RetirementFailure::Worker(error) => cerastream_core::jlog!(
                Error,
                "session retirement worker failed: {error}; lifecycle remains fenced"
            ),
        }
        self.failure = Some(failure);
        false
    }
}

impl Engine {
    pub(super) async fn settle_legacy_stop(
        &self,
        target: StartAttemptId,
    ) -> Result<cerastream_ipc::messages::StopResult, EngineError> {
        if let Some(deadline) = self.retirement_deadline() {
            let _settled = self.teardown_until(deadline).await;
        }
        let mut inner = self.inner.lock();
        self.reap_session_retirement(&mut inner);
        if let Some(slot) = inner
            .retiring
            .as_ref()
            .filter(|slot| slot.retained_legacy_id() == Some(&target))
        {
            return Err(if slot.failed() {
                EngineError::Internal("legacy stream release unconfirmed".into())
            } else {
                EngineError::StopRetiring(target)
            });
        }
        Ok(cerastream_ipc::messages::StopResult::idle())
    }

    /// Terminal paths restore the current preference; an intermediate graph
    /// replacement only waits for native release and keeps its bound backend.
    /// Returns true when native release has already settled and only restore is owed.
    fn request_terminal_audio_restore(&self, inner: &mut Inner, deadline: Instant) -> bool {
        let restore_only = inner.retiring.is_none();
        let retiring = inner
            .retiring
            .get_or_insert_with(|| SessionRetirement::new(false, deadline));
        self.start_handback(retiring);
        restore_only
    }

    fn start_handback(&self, retiring: &mut SessionRetirement) {
        if std::mem::replace(&mut retiring.restore_audio, true) || retiring.failure.is_some() {
            return;
        }
        let native = retiring.native_released.clone();
        let kept = Arc::clone(&self.kept_capture);
        let preview = Arc::clone(&self.preview_leg);
        let meter = Arc::clone(&self.audio_meter);
        let bus = Arc::clone(&self.bus);
        retiring.task.spawn_blocking_on(
            move || {
                if native.is_some_and(|released| !*released.wait()) {
                    // The native job itself reports the failure, retaining its resources.
                    return Ok(None);
                }
                kept.wait_jobs();
                if !kept.release_all() {
                    return Err(RetirementFailure::Native {
                        _held: Unreleased::Capture { _capture: kept },
                    });
                }
                super::meter_bridge::release_stream_meter(&meter, &bus);
                preview.leave_session();
                Ok(None)
            },
            &retiring.runtime,
        );
    }

    pub(super) fn leave_to_operator_stop(&self, inner: &mut Inner) {
        inner.rebuild_cancel = None;
        if inner.session.is_none() {
            let deadline = inner
                .last_release_deadline
                .unwrap_or_else(|| Instant::now() + self.change_deadlines.lock().teardown());
            self.request_terminal_audio_restore(inner, deadline);
            inner.assembling = None;
            if inner.state != StreamState::Stopping {
                inner.state = StreamState::Stopping;
                self.publish_lifecycle(inner, Event::status(StreamState::Stopping, false, None));
            }
        }
    }

    pub(super) fn retirement_deadline(&self) -> Option<Instant> {
        self.inner
            .lock()
            .retiring
            .as_ref()
            .map(|slot| slot.deadline)
    }
    /// Save without applying when a launch or retirement already owns audio.
    pub(super) fn save_next_audio_backend(&self, backend: AudioBackend) -> bool {
        let mut inner = self.inner.lock();
        if inner.session.is_none()
            && inner
                .retiring
                .as_ref()
                .is_none_or(SessionRetirement::can_retry_idle_reload)
            && inner.state != StreamState::Starting
        {
            return false;
        }
        self.cfg.lock().audio.backend = backend;
        if let Some(reload) = inner
            .retiring
            .as_mut()
            .and_then(|owner| owner.idle_reload.as_mut())
        {
            reload.fail_request(EngineError::AudioBackendReloadSuperseded);
        }
        true
    }

    /// Install under lifecycle before yielding it. The same slot that fences
    /// Start during retirement now owns the apply and its pending preference.
    pub(super) fn install_idle_audio_reload(
        &self,
        backend: AudioBackend,
        before_commit: impl Future<Output = ()> + Send + 'static,
    ) -> oneshot::Receiver<Result<(), EngineError>> {
        let (reply, receipt) = oneshot::channel();
        let mut owner = SessionRetirement::new(
            true,
            Instant::now() + self.change_deadlines.lock().teardown(),
        );
        owner.idle_reload = Some(IdleReload::Pending { backend, reply });
        let mut inner = self.inner.lock();
        owner.apply_backend(self, backend, before_commit);
        inner.retiring = Some(owner);
        self.publish_authority(&inner);
        receipt
    }

    /// Called under lifecycle, which also orders idle backend owner installation.
    /// The terminal stream moves into the restore slot in the section that requests
    /// the restore, so it ends only when the reaper's final backend comparison
    /// matches. Clean terminals can settle before replying, but restoration only
    /// gets the time left in teardown. A late release keeps the request on its slot.
    pub(super) async fn settle_terminal_audio(&self, deadline: Option<Instant>) -> bool {
        let native_released = {
            let mut inner = self.inner.lock();
            let native_released = self.request_terminal_audio_restore(
                &mut inner,
                deadline
                    .unwrap_or_else(|| Instant::now() + self.change_deadlines.lock().teardown()),
            );
            inner.finish_attempt();
            self.publish_authority(&inner);
            native_released
        };
        if let Some(deadline) = deadline.filter(|_| native_released) {
            let _settlement = self.teardown_until(deadline).await;
        }
        #[cfg(test)]
        {
            let barrier = self.terminal_settled.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("terminal observer");
                resume.await.expect("resume terminal");
            }
        }
        native_released
    }

    // lifecycle → inner. The task never locks inner, and the slot is installed
    // before releasing inner; cancellation at any later await cannot lose it.
    pub(super) fn retire_session(&self) {
        let mut inner = self.inner.lock();
        inner.current_params = None;
        inner.state = StreamState::Idle;
        let Some(session) = inner.session.take() else {
            return;
        };
        self.install_retirement(&mut inner, session, false);
    }

    /// Transfer a graph even if it never reached `Inner.session`.
    pub(super) fn install_retirement(
        &self,
        inner: &mut Inner,
        mut session: Session,
        restore_audio: bool,
    ) {
        let media = super::authority::StopMedia::from_session(&session);
        session.cancel_reconnect();
        self.install_release(inner, restore_audio, move || {
            if !session.teardown_retained() {
                return Err(Unreleased::Session {
                    _session: Box::new(session),
                });
            }
            // A release is not acknowledged until the independent captures and
            // the transport's field-owned reaper are gone as well.
            if let Some(capture) = session.mic_release.take() {
                if !capture.release_all() {
                    session.mic_release = Some(capture);
                    return Err(Unreleased::Session {
                        _session: Box::new(session),
                    });
                }
            }
            drop(session);
            crate::memory_policy::after_session_drop();
            Ok(())
        });
        if let Some(slot) = &mut inner.retiring {
            slot.media = Some(media);
        }
    }

    pub(super) fn install_capture_retirement(
        &self,
        inner: &mut Inner,
        capture: Arc<CaptureRelease>,
        restore_audio: bool,
    ) {
        self.install_release(inner, restore_audio, move || {
            if capture.release_all() {
                Ok(())
            } else {
                Err(Unreleased::Capture { _capture: capture })
            }
        });
    }

    fn install_release(
        &self,
        inner: &mut Inner,
        restore_audio: bool,
        release: impl FnOnce() -> Result<(), Unreleased> + Send + 'static,
    ) {
        struct NativeReceipt(Arc<OnceLock<bool>>);
        impl Drop for NativeReceipt {
            fn drop(&mut self) {
                self.0.get_or_init(|| false);
            }
        }
        let deadline = Instant::now() + self.change_deadlines.lock().teardown();
        inner.last_release_deadline = Some(deadline);
        let mut retiring = SessionRetirement::new(false, deadline);
        let native = Arc::new(OnceLock::new());
        retiring.native_released = Some(Arc::clone(&native));
        let receipt = NativeReceipt(native);
        retiring.task.spawn_blocking(move || {
            let receipt = receipt;
            release().map_err(|held| RetirementFailure::Native { _held: held })?;
            receipt.0.get_or_init(|| true);
            Ok(None)
        });
        if restore_audio {
            self.start_handback(&mut retiring);
        }
        inner.retiring = Some(retiring);
    }

    pub(super) fn poll_session_retirement(&self) -> bool {
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        self.reap_session_retirement(&mut inner)
    }

    fn reap_session_retirement(&self, inner: &mut Inner) -> bool {
        let reaped = self.reap_slot(inner);
        // Vacancy and the recorded end change here without a lifecycle edge.
        self.publish_authority(inner);
        reaped
    }

    fn reap_slot(&self, inner: &mut Inner) -> bool {
        let Some(retiring) = inner.retiring.as_mut() else {
            return true;
        };
        if !retiring.poll() {
            let failed = retiring.failure.is_some();
            let end = failed
                .then(|| retiring.end(StopOutcome::Quarantined))
                .flatten();
            let settlement = failed
                .then(|| retiring.take_stop_settlement(StopOutcome::Quarantined))
                .flatten();
            let dropped = match (&retiring.failure, retiring.idle_reload.as_mut()) {
                (Some(failure), Some(reload)) => {
                    let (error, agreement) = match failure {
                        RetirementFailure::BackendApply { error, agreement } => {
                            (error.clone(), *agreement)
                        }
                        _ => (
                            EngineError::Internal("idle audio backend worker failed".into()),
                            None,
                        ),
                    };
                    reload.fail_request(error);
                    agreement == Some(self.cfg.lock().audio.backend)
                }
                _ => false,
            };
            if let Some(end) = end {
                inner.last_end = Some(end);
            }
            if let Some(settlement) = settlement {
                self.publish_lifecycle(
                    inner,
                    Event::status(StreamState::Stopping, false, None)
                        .with_attempt(Some(settlement.attempt_id.clone()))
                        .with_stop_settlement(Some(settlement)),
                );
            }
            if dropped {
                inner.retiring = None;
                return true;
            }
            return false;
        }
        if let Some(IdleReload::Pending { backend, .. }) = &retiring.idle_reload {
            self.cfg.lock().audio.backend = *backend;
        }
        if retiring.restore_audio {
            let backend = self.cfg.lock().audio.backend;
            // A newer accepted choice keeps the slot until applied.
            if retiring.applied_backend != Some(backend) {
                retiring.apply_backend(self, backend, std::future::ready(()));
                return false;
            }
        }
        if let Some(owner) = retiring.attempt.as_ref() {
            *owner.settlement.lock() = Settlement::Released;
        }
        let end = retiring.end(StopOutcome::Released);
        let settlement = retiring.take_stop_settlement(StopOutcome::Released);
        let reload = retiring.idle_reload.take();
        inner.retiring = None;
        if let Some(end) = end {
            inner.last_end = Some(end);
        }
        if inner.state == StreamState::Stopping {
            inner.state = StreamState::Idle;
            self.publish_lifecycle(
                inner,
                Event::status(StreamState::Idle, false, None).with_stop_settlement(settlement),
            );
        }
        if let Some(IdleReload::Pending { reply, .. }) = reload {
            let _caller = reply.send(Ok(()));
        }
        true
    }

    pub(super) async fn await_session_retirement(&self) {
        while !self.poll_session_retirement() {
            if self
                .inner
                .lock()
                .retiring
                .as_ref()
                .is_some_and(|retirement| retirement.failure.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The caller holds lifecycle, so supervision cannot reap between deciding
    /// Stop is pending and arming its terminal edge on the retained owner.
    pub(super) async fn settle_scoped_stop(
        &self,
        owner: &Arc<AttemptOwner>,
        started_retirement: bool,
    ) -> Result<(), EngineError> {
        let committed = owner.committed.load(Ordering::Acquire);
        // A committed owner already in retirement (including after a transition)
        // has had its bounded wait. Keep the existing partial-Start behavior.
        let wait = (started_retirement || !committed || owner.cause() == Some(StopCause::Operator))
            && self
                .inner
                .lock()
                .retiring
                .as_ref()
                .is_some_and(|retiring| retiring.failure.is_none());
        if let Some(deadline) = self.retirement_deadline().filter(|_| wait) {
            let _outcome = self.teardown_until(deadline).await;
        }
        let mut inner = self.inner.lock();
        self.reap_session_retirement(&mut inner);
        let settlement = *owner.settlement.lock();
        match settlement {
            Settlement::Released
                if inner.retiring.is_none()
                    && inner.session.is_none()
                    && inner.state == StreamState::Idle =>
            {
                Ok(())
            }
            Settlement::Retiring if committed => {
                if inner.session.is_some()
                    || inner.attempt_owner.is_some()
                    || !matches!(inner.state, StreamState::Idle | StreamState::Stopping)
                {
                    return Err(inconsistent_stop());
                }
                let retiring = inner
                    .retiring
                    .as_mut()
                    .filter(|retiring| {
                        retiring.failure.is_none()
                            && retiring
                                .attempt_owner()
                                .is_some_and(|current| Arc::ptr_eq(current, owner))
                    })
                    .ok_or_else(inconsistent_stop)?;
                retiring.stop_pending = true;
                if inner.state == StreamState::Idle {
                    // Transaction Idle was not a release receipt. Explicit Stop now
                    // projects the still-fenced owner until its release settles.
                    inner.state = StreamState::Stopping;
                    self.publish_lifecycle(
                        &inner,
                        Event::status(StreamState::Stopping, false, None)
                            .with_attempt(Some(owner.id.clone())),
                    );
                }
                Err(EngineError::StopRetiring(owner.id.clone()))
            }
            Settlement::Released => Err(inconsistent_stop()),
            Settlement::Active | Settlement::Retiring | Settlement::Quarantined => {
                owner.release_result()
            }
        }
    }

    pub(crate) async fn teardown_bounded(&self, deadline: Duration) -> Result<(), TeardownTimeout> {
        self.teardown_until(Instant::now() + deadline).await
    }

    pub(super) async fn teardown_until(&self, deadline: Instant) -> Result<(), TeardownTimeout> {
        tokio::time::timeout_at(deadline, self.await_session_retirement())
            .await
            .map_err(|_| TeardownTimeout)?;
        if self.inner.lock().retiring.is_some() {
            return Err(TeardownTimeout);
        }
        Ok(())
    }

    /// Whether the unit is healthy for a WATCHDOG=1 ping: idle is healthy only after
    /// outstanding session retirement completes; streaming requires program
    /// production and either accepted payload or bounded reconnect progress.
    #[must_use]
    pub fn watchdog_healthy(&self) -> bool {
        self.watchdog_healthy_with_clock(|| self.now_ms())
    }

    #[cfg(test)]
    pub(crate) fn watchdog_healthy_at(&self, now: u64) -> bool {
        self.watchdog_healthy_with_clock(|| now)
    }

    fn watchdog_healthy_with_clock(&self, now_ms: impl FnOnce() -> u64) -> bool {
        let inner = self.inner.lock();
        if inner.retiring.is_some() {
            return false;
        }
        match &inner.session {
            None => true,
            Some(s) => s.watchdog_healthy_at(now_ms()),
        }
    }

    /// Reap only completed ownership; native teardown and preview rearm run on the
    /// retained task, never on this supervision thread. Busy locks skip this tick.
    pub fn session_retirement_tick(&self) {
        let Ok(_lifecycle) = self.lifecycle.try_lock() else {
            return;
        };
        self.poll_session_retirement();
    }
}

fn inconsistent_stop() -> EngineError {
    EngineError::Internal("Start attempt release disagrees with the current lifecycle".into())
}

pub(super) struct SessionPreviewControl {
    pub(super) inner: Arc<Mutex<Inner>>,
    pub(super) preview: Arc<SharedPreviewLeg>,
}

impl LegControl for SessionPreviewControl {
    fn activate(&self, input_id: Option<&str>) -> PreviewActivation {
        if self.inner.lock().retiring.is_some() {
            return PreviewActivation::Failed(PreviewSourceFailure::DeviceBusy);
        }
        self.preview.activate(input_id)
    }

    fn session_failure(&self) -> Option<PreviewSourceFailure> {
        self.preview.session_failure()
    }

    fn deactivate(&self) {
        self.preview.deactivate();
    }

    fn mse_consumer_started(&self) {
        self.preview.mse_consumer_started();
    }

    fn mse_consumer_stopped(&self) {
        self.preview.mse_consumer_stopped();
    }
}
