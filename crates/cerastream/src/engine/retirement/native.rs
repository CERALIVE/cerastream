//! Native retirement calls cannot be cancelled, joined by Tokio, or dropped on
//! the control plane. The slot's deadline governs their receipts, not execution.

use std::mem::ManuallyDrop;
use std::sync::{mpsc, Arc};
use std::thread;

use super::{CaptureRelease, Instant, RetirementFailure, TaskResult, Unreleased};

pub(super) fn release_detached_capture(
    kept: Arc<CaptureRelease>,
    deadline: Instant,
) -> Result<(), RetirementFailure> {
    if Instant::now() >= deadline {
        return Err(RetirementFailure::Deadline);
    }
    kept.wait_jobs();
    if !kept.release_all() {
        return Err(RetirementFailure::Native {
            _held: Unreleased::Capture { _capture: kept },
        });
    }
    Ok(())
}

pub(super) fn run(
    deadline: Instant,
    stage: &'static str,
    body: impl FnOnce() -> TaskResult + Send + 'static,
) -> impl std::future::Future<Output = TaskResult> {
    let (keep, until_slot_drops) = mpsc::channel();
    let (done, receipt) = tokio::sync::oneshot::channel();
    // If OS thread creation fails, even dropping the closure may call native
    // destructors. Keep its captured custody until process exit in that case.
    let body = ManuallyDrop::new(body);
    let worker = thread::Builder::new().name(stage.into()).spawn(move || {
        match ManuallyDrop::into_inner(body)() {
            Err(RetirementFailure::Native { _held: held }) => {
                let _waiter = done.send((Instant::now(), None));
                let _slot = until_slot_drops.recv();
                drop(held);
            }
            result => {
                let _waiter = done.send((Instant::now(), Some(result)));
            }
        }
    });
    async move {
        let reason = if worker.is_err() {
            "could not start native worker"
        } else {
            match tokio::time::timeout_at(deadline, receipt).await {
                Ok(Ok((at, Some(result)))) if at <= deadline => return result,
                Ok(Ok((at, None))) if at <= deadline => "release could not be verified",
                Ok(Err(_)) => return Err(RetirementFailure::Abandoned),
                Ok(Ok(_)) | Err(_) => "native worker exceeded the retirement deadline",
            }
        };
        Err(RetirementFailure::Unconfirmed {
            stage,
            reason,
            _keep: keep,
        })
    }
}
