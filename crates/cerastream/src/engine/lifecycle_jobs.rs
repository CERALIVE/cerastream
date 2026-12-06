use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::StreamState;
use parking_lot::Mutex;
use tokio::sync::Notify;

use super::{teardown_off_worker, Engine};

/// Admission and task lifetime, independent of the response waiter.
#[derive(Default)]
pub(super) struct LifecycleJobs {
    state: Mutex<State>,
    empty: Notify,
}

#[derive(Default)]
struct State {
    sealed: bool,
    accepted: usize,
}

pub(super) struct Permit(Arc<LifecycleJobs>);

#[cfg(test)]
pub(super) type TestBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

impl LifecycleJobs {
    pub(super) fn admit(self: &Arc<Self>) -> Result<Permit, EngineError> {
        let mut state = self.state.lock();
        if state.sealed {
            return Err(shutting_down());
        }
        state.accepted += 1;
        Ok(Permit(Arc::clone(self)))
    }

    pub(super) fn check_open(&self) -> Result<(), EngineError> {
        self.while_open(|| Ok(()))
    }

    /// Order the admission decision with sealing, not with completion of the
    /// already-admitted native work. The closure must not await or open media.
    pub(super) fn while_open<T>(
        &self,
        admit: impl FnOnce() -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let state = self.state.lock();
        if state.sealed {
            return Err(shutting_down());
        }
        admit()
    }

    #[cfg(test)]
    pub(super) fn has_work(&self) -> bool {
        self.state.lock().accepted != 0
    }

    pub(super) async fn seal_and_drain(&self) {
        self.state.lock().sealed = true;
        loop {
            let empty = self.empty.notified();
            if self.state.lock().accepted == 0 {
                return;
            }
            empty.await;
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.accepted -= 1;
        if state.accepted == 0 {
            self.0.empty.notify_one();
        }
    }
}

fn shutting_down() -> EngineError {
    EngineError::Internal("engine is shutting down".to_string())
}

impl Engine {
    /// SIGTERM shutdown: after the caller stops IPC accepts, seal connection
    /// jobs, drain accepted work, then tear down in the ADR-0005 order.
    pub async fn shutdown(&self) {
        self.lifecycle_jobs.seal_and_drain().await;
        self.close_runner().await;
        {
            let mut inner = self.inner.lock();
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            inner.transition_scheduled = false;
            inner.cancel_capture_transition();
        }
        let _lifecycle = self.lifecycle.lock().await;
        let retire = {
            let inner = self.inner.lock();
            // A legacy stream with an accepted Stop ends with its cause, retired.
            inner.attempt_owner.is_some()
                || inner
                    .legacy_stream
                    .as_ref()
                    .is_some_and(|legacy| legacy.record.accepted())
        };
        if retire {
            self.retire_current_stream(true);
        }
        let idle_reload = self
            .inner
            .lock()
            .retiring
            .as_ref()
            .is_some_and(super::retirement::SessionRetirement::has_idle_reload);
        if idle_reload {
            let budget = self.change_deadlines.lock().teardown();
            let _settlement = self.teardown_bounded(budget).await;
        } else {
            self.await_session_retirement().await;
        }
        // A failed native release remains fenced for the rest of this process.
        if self.inner.lock().retiring.is_some() {
            return;
        }
        let session = {
            let mut inner = self.inner.lock();
            inner.write_state(StreamState::Stopping);
            inner.current_params = None;
            inner.session.take()
        };
        self.known_good.lock().forget_candidate();
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        self.preview_leg.leave_session();
        self.inner.lock().write_state(StreamState::Idle);
    }
}
