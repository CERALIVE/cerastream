//! Program-session retirement ownership, independent of the RPC waiter's lifetime.

use std::sync::Arc;
use std::time::Duration;

use cerastream_core::preview::{LegControl, PreviewActivation, PreviewSourceFailure};
use cerastream_ipc::messages::StreamState;
use parking_lot::Mutex;
use tokio::task::JoinSet;

use super::teardown::TeardownTimeout;
use super::{Engine, Inner, Session, SharedPreviewLeg};

pub(super) struct SessionRetirement {
    task: JoinSet<Result<(), Box<Session>>>,
    failed: bool,
    failed_session: Option<Box<Session>>,
}

impl SessionRetirement {
    fn poll(&mut self) -> bool {
        if self.failed {
            return false;
        }
        match self.task.try_join_next() {
            Some(Ok(Ok(()))) => true,
            Some(result) => {
                if let Ok(Err(session)) = result {
                    self.failed_session = Some(session);
                }
                self.failed = true;
                cerastream_core::jlog!(
                    Error,
                    "session retirement failed; capture remains fenced until service restart"
                );
                false
            }
            None => false,
        }
    }
}

impl Engine {
    // lifecycle → inner. The task never locks inner, and the slot is installed
    // before releasing inner; cancellation at any later await cannot lose it.
    pub(super) fn retire_session(&self) {
        let mut inner = self.inner.lock();
        inner.current_params = None;
        inner.state = StreamState::Idle;
        let Some(mut session) = inner.session.take() else {
            return;
        };
        let preview = Arc::clone(&self.preview_leg);
        let meter = Arc::clone(&self.audio_meter);
        let bus = Arc::clone(&self.bus);
        let mut task = JoinSet::new();
        task.spawn_blocking(move || {
            let released = session.teardown_retained();
            if !released {
                return Err(Box::new(session));
            }
            // The independent audio bridge and SRT reaper release in field Drop.
            // Neither the NULL return nor teardown's last statement acknowledges them.
            drop(session);
            super::meter_bridge::release_stream_meter(&meter, &bus);
            preview.leave_session();
            Ok(())
        });
        inner.retiring = Some(SessionRetirement {
            task,
            failed: false,
            failed_session: None,
        });
    }

    pub(super) fn poll_session_retirement(&self) -> bool {
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        match inner.retiring.as_mut() {
            Some(retiring) => {
                if !retiring.poll() {
                    return false;
                }
                inner.retiring = None;
                true
            }
            None => true,
        }
    }

    pub(super) async fn await_session_retirement(&self) {
        while !self.poll_session_retirement() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    pub(crate) async fn teardown_bounded(&self, deadline: Duration) -> Result<(), TeardownTimeout> {
        tokio::time::timeout(deadline, self.await_session_retirement())
            .await
            .map_err(|_| TeardownTimeout)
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
