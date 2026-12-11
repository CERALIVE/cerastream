//! Guarded capture transitions that can outlive their bounded caller.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use parking_lot::{Condvar, Mutex};

mod inventory;
use self::inventory::InventoryReads;

pub(in crate::engine) const RELEASE_WAIT: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
pub(in crate::engine) struct CaptureRelease {
    elements: Mutex<Vec<Retained>>,
    pending: Mutex<Vec<Pending>>,
    inventory: Arc<InventoryReads>,
    quarantined: AtomicBool,
    /// One closer at a time: a recovery pass or a handback's `release_all`.
    closing: Mutex<()>,
    build_until: Mutex<Option<Instant>>,
    jobs: Mutex<usize>,
    jobs_changed: Condvar,
    cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
}

pub(in crate::engine) struct CaptureJob(Arc<CaptureRelease>);

impl Drop for CaptureJob {
    fn drop(&mut self) {
        *self.0.jobs.lock() -= 1;
        self.0.jobs_changed.notify_all();
    }
}

/// An element held until it is confirmed closed, with the cameras its
/// capture-leg names say it opened, read once when it was retained.
#[derive(Debug)]
struct Retained {
    element: gst::Element,
    cameras: Vec<String>,
}

#[derive(Debug)]
struct Pending {
    element: Option<gst::Element>,
    worker: Option<NativeWorker>,
}

#[derive(Debug)]
struct NativeWorker {
    done: Arc<OnceLock<()>>,
    join: JoinHandle<()>,
}

impl NativeWorker {
    fn spawn(run: impl FnOnce() + Send + 'static) -> Self {
        struct Notify(Arc<OnceLock<()>>);
        impl Drop for Notify {
            fn drop(&mut self) {
                self.0.get_or_init(|| ());
            }
        }
        let done = Arc::new(OnceLock::new());
        let notify = Notify(Arc::clone(&done));
        let join = std::thread::spawn(move || {
            let _notify = notify;
            run();
        });
        Self { done, join }
    }
}

impl CaptureRelease {
    pub(in crate::engine) fn read_inventory_timings<T>(
        &self,
        path: &str,
        probe: impl FnOnce() -> T,
    ) -> Option<T> {
        self.inventory.read(path, probe)
    }

    pub(in crate::engine) fn closing_camera_nodes<T>(
        &self,
        root: &gst::Element,
        close: impl FnOnce(&gst::Element) -> T,
    ) -> T {
        self.inventory
            .closing(root, InventoryReads::deadline(), close)
    }

    pub(in crate::engine) fn hold_job(self: &Arc<Self>) -> CaptureJob {
        *self.jobs.lock() += 1;
        CaptureJob(Arc::clone(self))
    }

    pub(in crate::engine) fn wait_jobs(&self) {
        let mut jobs = self.jobs.lock();
        while *jobs != 0 {
            self.jobs_changed.wait(&mut jobs);
        }
    }

    pub(in crate::engine) fn building(
        until: Instant,
        cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    ) -> Self {
        Self {
            build_until: Mutex::new(Some(until)),
            cancel,
            ..Self::default()
        }
    }

    pub(in crate::engine) fn cancel(&self) -> Option<Arc<cerastream_transport::ReconnectCancel>> {
        self.cancel.clone()
    }

    pub(in crate::engine) fn admit(&self) -> Result<(), cerastream_ipc::EngineError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.check().is_err())
        {
            return Err(cerastream_ipc::EngineError::StartCancelled);
        }
        Ok(())
    }

    pub(in crate::engine) fn finish_build(&self) -> bool {
        self.build_until
            .lock()
            .take()
            .is_none_or(|until| Instant::now() < until)
    }

    pub(in crate::engine) fn deadline(&self, limit: Duration) -> Instant {
        let local = Instant::now() + limit;
        self.build_deadline()
            .map_or(local, |until| until.min(local))
    }

    pub(in crate::engine) fn build_deadline(&self) -> Option<Instant> {
        *self.build_until.lock()
    }

    pub(super) fn building_expired(&self) -> bool {
        self.build_until
            .lock()
            .is_some_and(|until| Instant::now() >= until)
    }

    pub(in crate::engine) fn retain(&self, element: &impl IsA<gst::Element>) {
        let element = element.upcast_ref();
        let mut elements = self.elements.lock();
        if !elements.iter().any(|held| &held.element == element) {
            elements.push(Retained {
                element: element.clone(),
                cameras: opened_on(element),
            });
        }
    }

    /// A native step runs with a retained element; a timeout transfers its join
    /// to the same release owner rather than granting a new capture lease.
    pub(in crate::engine) fn transition<T: Send + 'static>(
        &self,
        element: &impl IsA<gst::Element>,
        timeout: Duration,
        step: impl FnOnce(&gst::Element) -> T + Send + 'static,
    ) -> Option<T> {
        self.transition_until(element, self.deadline(timeout), step)
    }

    pub(in crate::engine) fn transition_until<T: Send + 'static>(
        &self,
        element: &impl IsA<gst::Element>,
        until: Instant,
        step: impl FnOnce(&gst::Element) -> T + Send + 'static,
    ) -> Option<T> {
        if Instant::now() >= until {
            return None;
        }
        let cancel = self.cancel();
        self.run_native(element, until, move |element| {
            (Instant::now() < until && cancel.as_ref().is_none_or(|cancel| cancel.check().is_ok()))
                .then(|| step(element))
        })
        .flatten()
    }

    fn run_native<T: Send + 'static>(
        &self,
        element: &impl IsA<gst::Element>,
        until: Instant,
        step: impl FnOnce(&gst::Element) -> T + Send + 'static,
    ) -> Option<T> {
        let element = element.upcast_ref();
        let working = element.clone();
        self.run_owned(Some(element.clone()), until, move || step(&working))
    }

    pub(in crate::engine) fn run_encoder_probe<T: Send + 'static>(
        &self,
        end: Instant,
        probe: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        self.run_owned(None, end, probe)
    }

    fn run_owned<T: Send + 'static>(
        &self,
        element: Option<gst::Element>,
        until: Instant,
        step: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let working = element.clone();
        let inventory = Arc::clone(&self.inventory);
        let (done, receipt) = mpsc::sync_channel(0);
        let worker = NativeWorker::spawn(move || {
            if done.send(step()).is_err() {
                // The waiter expired while this native transition was in flight.
                // The owning join remains outstanding through the NULL transition.
                if working.as_ref().is_some_and(|element| {
                    !inventory.closing(element, InventoryReads::deadline(), request_null)
                }) {
                    cerastream_core::jlog!(
                        Error,
                        "timed-out native transition did not release capture"
                    );
                }
            }
        });
        match receipt.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(result) => worker.join.join().ok().map(|()| result),
            Err(_) => {
                drop(receipt);
                // Owned until its close is confirmed, whatever becomes of the worker.
                if let Some(element) = &element {
                    self.retain(element);
                }
                self.pending.lock().push(Pending {
                    element,
                    worker: Some(worker),
                });
                None
            }
        }
    }

    pub(in crate::engine) fn close(&self, element: &impl IsA<gst::Element>) -> bool {
        self.close_until(element, self.deadline(RELEASE_WAIT))
    }

    fn close_until(&self, element: &impl IsA<gst::Element>, until: Instant) -> bool {
        let root = element.upcast_ref();
        self.can_open();
        {
            let mut pending = self.pending.lock();
            if pending.iter().any(|job| job.element.as_ref() == Some(root)) {
                return false;
            }
            // These jobs own only their parts of the graph. Independent bridges
            // can close now; an overlapping close runs once its predecessors exit.
            let predecessors: Vec<_> = pending
                .iter()
                .filter(|job| {
                    job.element.as_ref().is_some_and(|element| {
                        root.has_as_ancestor(element) || element.has_as_ancestor(root)
                    })
                })
                .filter_map(|job| job.worker.as_ref().map(|worker| Arc::clone(&worker.done)))
                .collect();
            if !predecessors.is_empty() {
                self.retain(root);
                let closing = root.clone();
                let inventory = Arc::clone(&self.inventory);
                let worker = NativeWorker::spawn(move || {
                    for done in predecessors {
                        done.wait();
                    }
                    if !inventory.closing(&closing, InventoryReads::deadline(), request_null) {
                        cerastream_core::jlog!(Error, "deferred microphone close not acknowledged");
                    }
                });
                pending.push(Pending {
                    element: Some(root.clone()),
                    worker: Some(worker),
                });
                return false;
            }
        }
        let settled = if at_null(root) {
            Some(true)
        } else {
            let inventory = Arc::clone(&self.inventory);
            self.run_native(element, until, move |element| {
                inventory.closing(element, InventoryReads::deadline().min(until), request_null)
            })
        };
        match settled {
            Some(true) => {
                self.forget_closed(root);
                true
            }
            Some(false) => {
                self.retain_unconfirmed_close(root);
                false
            }
            None => false,
        }
    }

    fn forget_closed(&self, root: &gst::Element) {
        self.elements
            .lock()
            .retain(|held| held.element != *root && !held.element.has_as_ancestor(root));
    }

    pub(in crate::engine) fn retain_unconfirmed_close(&self, element: &gst::Element) {
        self.retain(element);
        let mut pending = self.pending.lock();
        if !pending
            .iter()
            .any(|job| job.element.as_ref() == Some(element))
        {
            pending.push(Pending {
                element: Some(element.clone()),
                worker: None,
            });
        }
    }

    /// Whether an element this owner has not confirmed closed was opened on one
    /// of `ids`. Every unconfirmed close stays retained until it reaches NULL.
    pub(in crate::engine) fn holds(&self, ids: &[String]) -> bool {
        self.elements.lock().iter().any(|held| {
            held.cameras.iter().any(|camera| ids.contains(camera)) && !at_null(&held.element)
        })
    }

    pub(in crate::engine) fn can_open(&self) -> bool {
        let mut jobs = self.pending.lock();
        if jobs.iter().any(|job| {
            job.worker
                .as_ref()
                .is_some_and(|worker| !worker.join.is_finished())
        }) {
            return false;
        }
        let mut index = 0;
        while let Some(job) = jobs.get_mut(index) {
            if job
                .worker
                .take()
                .is_some_and(|worker| worker.join.join().is_err())
            {
                self.quarantined.store(true, Ordering::Release);
            }
            if job.element.as_ref().is_none_or(at_null) {
                let job = jobs.swap_remove(index);
                if let Some(element) = job.element {
                    self.forget_closed(&element);
                }
            } else {
                index += 1;
            }
        }
        jobs.is_empty() && !self.quarantined.load(Ordering::Acquire)
    }

    /// Close again what an earlier close left unconfirmed once no worker still
    /// runs it, so a refusal that has passed frees its camera without a Stop.
    /// A pass skips while a handback releases, and spends one budget in all:
    /// what it does not reach goes first in the next pass.
    pub(in crate::engine) fn retry_unconfirmed(&self) {
        let Some(_pass) = self.closing.try_lock() else {
            return;
        };
        let until = self.deadline(RELEASE_WAIT);
        let mut stuck = Vec::new();
        self.pending.lock().retain_mut(|job| {
            let idle = job
                .worker
                .as_ref()
                .is_none_or(|worker| worker.done.get().is_some());
            match &job.element {
                Some(element) if idle && !at_null(element) => {
                    stuck.push((element.clone(), job.worker.take()));
                    false
                }
                _ => true,
            }
        });
        let mut deferred = Vec::new();
        for (element, worker) in stuck {
            if worker.is_some_and(|worker| worker.join.join().is_err()) {
                self.quarantined.store(true, Ordering::Release);
            }
            if Instant::now() < until {
                self.close_until(&element, until);
            } else {
                self.retain_unconfirmed_close(&element);
                deferred.push(element);
            }
        }
        // What the budget did not reach goes ahead of what this pass tried.
        self.pending.lock().sort_by_key(|job| {
            job.element
                .as_ref()
                .is_none_or(|element| !deferred.contains(element))
        });
    }

    /// Test seam: wait until every native worker this owner tracks has finished.
    #[cfg(test)]
    pub(in crate::engine) fn workers_finished(&self) {
        let done: Vec<_> = self
            .pending
            .lock()
            .iter()
            .filter_map(|job| job.worker.as_ref().map(|worker| Arc::clone(&worker.done)))
            .collect();
        for done in done {
            done.wait();
        }
    }

    /// Test seam: how many capture jobs release is waiting on right now.
    #[cfg(test)]
    pub(in crate::engine) fn jobs_held(&self) -> usize {
        *self.jobs.lock()
    }

    /// Test seam: the elements whose close this owner has not confirmed, by name.
    #[cfg(test)]
    pub(in crate::engine) fn unconfirmed(&self) -> Vec<String> {
        self.pending
            .lock()
            .iter()
            .filter_map(|job| job.element.as_ref())
            .map(|element| element.name().to_string())
            .collect()
    }

    pub(in crate::engine) fn release_all(&self) -> bool {
        // A recovery pass in flight finishes first, and none starts meanwhile.
        let _closing = self.closing.lock();
        let workers_released = self.join_native();
        // Closed in place, so `holds` sees each until it is confirmed NULL.
        let elements: Vec<gst::Element> = self
            .elements
            .lock()
            .iter()
            .map(|held| held.element.clone())
            .collect();
        // Parents were retained after their leaves; close from the outside in.
        let read_deadline = InventoryReads::deadline();
        for element in elements.iter().rev() {
            if !at_null(element) {
                self.inventory.closing(element, read_deadline, request_null);
            }
        }
        let mut elements = self.elements.lock();
        // An unstarted parent can already be NULL while its READY leaf is not.
        elements.retain(|held| !at_null(&held.element));
        elements.is_empty() && workers_released
    }

    pub(in crate::engine) fn join_native(&self) -> bool {
        let mut released = true;
        let pending = std::mem::take(&mut *self.pending.lock());
        for job in pending {
            released &= job.worker.is_none_or(|worker| worker.join.join().is_ok());
        }
        released && !self.quarantined.load(Ordering::Acquire)
    }

    pub(in crate::engine) fn guard(&self, element: &impl IsA<gst::Element>) -> CaptureGuard<'_> {
        self.retain(element);
        CaptureGuard {
            owner: self,
            element: Some(element.upcast_ref().clone()),
        }
    }
}

pub(in crate::engine) struct CaptureGuard<'a> {
    owner: &'a CaptureRelease,
    element: Option<gst::Element>,
}

impl CaptureGuard<'_> {
    pub(in crate::engine) fn transfer(mut self) {
        self.element = None;
    }
}

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        if let Some(element) = self.element.take() {
            self.owner.close(&element);
        }
    }
}

fn at_null(element: &gst::Element) -> bool {
    let (status, current, pending) = element.state(gst::ClockTime::ZERO);
    status.is_ok()
        && current == gst::State::Null
        && pending == gst::State::VoidPending
        && element.downcast_ref::<gst::Bin>().is_none_or(|bin| {
            bin.iterate_recurse().into_iter().all(|child| {
                child.is_ok_and(|child| {
                    let (status, current, pending) = child.state(gst::ClockTime::ZERO);
                    status.is_ok()
                        && current == gst::State::Null
                        && pending == gst::State::VoidPending
                })
            })
        })
}

/// The cameras `element` and its children carry capture-leg names for.
fn opened_on(element: &gst::Element) -> Vec<String> {
    let named = |element: &gst::Element| {
        crate::engine::capture_rebind::bus_error::capture_leg_id_from_element_name(
            element.name().as_str(),
        )
        .map(str::to_string)
    };
    let children = element.downcast_ref::<gst::Bin>().map(|bin| {
        bin.iterate_recurse()
            .into_iter()
            .filter_map(|child| child.ok().and_then(|child| named(&child)))
            .collect::<Vec<_>>()
    });
    named(element)
        .into_iter()
        .chain(children.into_iter().flatten())
        .collect()
}

pub(in crate::engine) fn request_null(element: &gst::Element) -> bool {
    element.set_state(gst::State::Null).is_ok() && at_null(element)
}
