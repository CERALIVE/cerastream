//! Native retirement calls cannot be cancelled, joined by Tokio, or dropped on
//! the control plane. The slot's deadline governs their receipts, not execution.

use std::mem::ManuallyDrop;
use std::sync::{mpsc, Arc};
use std::thread;

use tokio::sync::oneshot;

use super::{CaptureRelease, Instant, RetirementFailure, TaskResult, Unreleased};

/// Close every camera the graph had already let go. Only the closes decide:
/// lateness is the slot's to report, and never undoes a verified release.
pub(super) fn release_detached_capture(kept: Arc<CaptureRelease>) -> Result<(), RetirementFailure> {
    kept.wait_jobs();
    if !kept.release_all() {
        return Err(RetirementFailure::Native {
            _held: Unreleased::Capture { _capture: kept },
        });
    }
    Ok(())
}

/// One native call on its own thread. It runs until it returns, whatever its
/// waiter does, and holds what it could not release until `keep` is dropped.
pub(super) struct Job {
    call: Call,
    receipt: oneshot::Receiver<Receipt>,
}

/// The call's own result, or `None` if it still holds what it could not release.
type Receipt = Option<TaskResult>;

struct Call {
    stage: &'static str,
    started: bool,
    keep: mpsc::Sender<()>,
}

impl Call {
    fn read(self, received: Result<Receipt, oneshot::error::RecvError>) -> TaskResult {
        let reason = match received {
            _ if !self.started => "could not start native worker",
            Ok(Some(result)) => return result,
            Ok(None) => "release could not be verified",
            Err(_) => return Err(RetirementFailure::Abandoned),
        };
        Err(RetirementFailure::Unconfirmed {
            stage: self.stage,
            reason,
            _keep: self.keep,
        })
    }
}

impl Job {
    pub(super) fn start(
        stage: &'static str,
        body: impl FnOnce() -> TaskResult + Send + 'static,
    ) -> Self {
        let (keep, until_slot_drops) = mpsc::channel();
        let (done, receipt) = oneshot::channel();
        // If OS thread creation fails, even dropping the closure may call native
        // destructors. Keep its captured custody until process exit in that case.
        let body = ManuallyDrop::new(body);
        let worker =
            thread::Builder::new().name(stage.into()).spawn(
                move || match ManuallyDrop::into_inner(body)() {
                    Err(RetirementFailure::Native { _held: held }) => {
                        let _waiter = done.send(None);
                        let _slot = until_slot_drops.recv();
                        drop(held);
                    }
                    result => {
                        let _waiter = done.send(Some(result));
                    }
                },
            );
        Self {
            call: Call {
                stage,
                started: worker.is_ok(),
                keep,
            },
            receipt,
        }
    }

    /// What the call returned, however late.
    pub(super) async fn finish(self) -> TaskResult {
        let received = self.receipt.await;
        self.call.read(received)
    }

    /// [`Self::finish`] for a caller on a native thread of its own.
    pub(super) fn wait(self) -> TaskResult {
        let received = self.receipt.blocking_recv();
        self.call.read(received)
    }

    /// What the call returned by `deadline`, or the call, still running.
    pub(super) async fn by(mut self, deadline: Instant) -> Result<TaskResult, Self> {
        match tokio::time::timeout_at(deadline, &mut self.receipt).await {
            Ok(received) => Ok(self.call.read(received)),
            Err(_) => Err(self),
        }
    }

    /// Call `overdue` once `deadline` passes, or once the work itself reports a
    /// limit through `cutoff`, then keep waiting for what the work returns.
    pub(super) async fn settle(
        mut self,
        deadline: Instant,
        cutoff: oneshot::Receiver<()>,
        overdue: impl FnOnce(),
    ) -> TaskResult {
        tokio::select! {
            biased;
            received = &mut self.receipt => return self.call.read(received),
            Ok(()) = cutoff => {}
            () = tokio::time::sleep_until(deadline) => {}
        }
        overdue();
        self.finish().await
    }
}
