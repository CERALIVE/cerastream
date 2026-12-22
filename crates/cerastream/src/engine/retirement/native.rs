//! Native retirement calls cannot be cancelled, joined by Tokio, or dropped on
//! the control plane. The slot's deadline governs their receipts, not execution.

use std::future::Future;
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
    stage: &'static str,
    started: bool,
    receipt: oneshot::Receiver<(Instant, Option<TaskResult>)>,
    keep: mpsc::Sender<()>,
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
                        let _waiter = done.send((Instant::now(), None));
                        let _slot = until_slot_drops.recv();
                        drop(held);
                    }
                    result => {
                        let _waiter = done.send((Instant::now(), Some(result)));
                    }
                },
            );
        Self {
            stage,
            started: worker.is_ok(),
            receipt,
            keep,
        }
    }

    /// The call's own result and when it came, or why nothing was released.
    async fn returned(&mut self) -> Result<(Instant, TaskResult), &'static str> {
        if !self.started {
            return Err("could not start native worker");
        }
        match (&mut self.receipt).await {
            Ok((at, Some(result))) => Ok((at, result)),
            Ok((_, None)) => Err("release could not be verified"),
            Err(_) => Ok((Instant::now(), Err(RetirementFailure::Abandoned))),
        }
    }

    fn unconfirmed(self, reason: &'static str) -> RetirementFailure {
        RetirementFailure::Unconfirmed {
            stage: self.stage,
            reason,
            _keep: self.keep,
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
        let in_time = tokio::select! {
            biased;
            returned = self.returned() => Some(returned),
            Ok(()) = cutoff => None,
            () = tokio::time::sleep_until(deadline) => None,
        };
        let returned = match in_time {
            Some(returned) => returned,
            None => {
                overdue();
                self.returned().await
            }
        };
        match returned {
            Ok((_, result)) => result,
            Err(reason) => Err(self.unconfirmed(reason)),
        }
    }
}

/// Run a call whose result counts only by `deadline`.
pub(super) fn run(
    deadline: Instant,
    stage: &'static str,
    body: impl FnOnce() -> TaskResult + Send + 'static,
) -> impl Future<Output = TaskResult> {
    let mut job = Job::start(stage, body);
    async move {
        let reason = match tokio::time::timeout_at(deadline, job.returned()).await {
            Ok(Ok((at, result))) if at <= deadline => return result,
            Ok(Err(reason)) => reason,
            Ok(Ok(_)) | Err(_) => "native worker exceeded the retirement deadline",
        };
        Err(job.unconfirmed(reason))
    }
}
