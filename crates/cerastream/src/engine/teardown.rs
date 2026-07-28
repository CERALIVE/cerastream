//! Session teardown — the ADR-0005 ordered unwind, and its BOUNDED variant.
//!
//! Extracted from the engine facade so the transactional config change (Todo 9)
//! has one place to reach for both shapes:
//!
//! * [`teardown_off_worker`] — the unchanged, UNBOUNDED unwind `stop`/`shutdown`
//!   use. It blocks for as long as the pipeline takes; the async worker stays
//!   free because the whole sequence runs on a `spawn_blocking` thread.
//! * [`teardown_bounded`] — the same unwind under a deadline. A config-change
//!   transaction cannot afford an unbounded phase: its whole point is a bound the
//!   orchestrator can size a timeout from. An overrun is NOT retried and does NOT
//!   fall through to building a replacement session — see [`TeardownTimeout`].

use std::sync::atomic::Ordering;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use super::Session;

/// A teardown that did not finish inside its deadline.
///
/// The blocking join is left running (detached) rather than killed — there is no
/// safe way to abort a GStreamer NULL transition mid-flight. The caller has
/// ALREADY taken the session out of engine state, so the orphaned unwind owns the
/// only remaining handle and no second session can be built against the same
/// devices. This is why an overrun is terminal for the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TeardownTimeout;

impl Session {
    /// Tear the session down in the ADR-0005 order: stop the bitrate loop, bring
    /// the pipeline to NULL (which ends the appsink → transport sends), then close
    /// the transport, then stop the bus reader.
    pub(crate) fn teardown(&mut self) {
        self.audio_stop.store(true, Ordering::Release);
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        self.bitrate_stop.store(true, Ordering::Release);
        if let Some(h) = self.bitrate_thread.take() {
            let _ = h.join();
        }
        // The bus stop flag goes up BEFORE the NULL transition so the flush a
        // NULL transition produces cannot be re-published as a spurious
        // runtime_error after a clean stop; the join still happens last.
        self.bus_stop.store(true, Ordering::Release);
        let _ = self.pipeline.set_state(gst::State::Null);
        self.transport.stop();
        if let Some(h) = self.bus_thread.take() {
            let _ = h.join();
        }
    }
}

/// Run a session's blocking [`Session::teardown`] (thread joins + the GStreamer
/// NULL transition + transport close) on a `spawn_blocking` thread, so the async
/// IPC worker that called `stop`/`shutdown` stays free to answer other RPCs. The
/// whole ADR-0005 ordered sequence (pipeline NULL → transport close) lives inside
/// the single closure, never split.
pub(crate) async fn teardown_off_worker(mut session: Session) {
    let _ = tokio::task::spawn_blocking(move || session.teardown()).await;
}

/// [`teardown_off_worker`] under a deadline (Todo 9). `Ok(())` once the unwind
/// completed; [`TeardownTimeout`] when it did not — the join task is abandoned,
/// never awaited again, so the caller returns promptly and can publish its
/// terminal escalation before the watchdog/exit path notices anything.
pub(crate) async fn teardown_bounded(
    mut session: Session,
    deadline: Duration,
) -> Result<(), TeardownTimeout> {
    let join = tokio::task::spawn_blocking(move || session.teardown());
    match tokio::time::timeout(deadline, join).await {
        Ok(_) => Ok(()),
        Err(_) => Err(TeardownTimeout),
    }
}
