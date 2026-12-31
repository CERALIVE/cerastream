//! Guarded capture transitions that can outlive their bounded caller.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use parking_lot::{Condvar, Mutex};

mod detached;
mod inventory;
use self::inventory::InventoryReads;

pub(in crate::engine) const RELEASE_WAIT: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
pub(in crate::engine) struct CaptureRelease {
    #[cfg(test)]
    pub(in crate::engine) timing: super::timing::StartupTrace,
    /// A test that is not about the close bound can lift it for its own engine.
    #[cfg(test)]
    pub(in crate::engine) close_wait: Option<Duration>,
    elements: Mutex<Vec<Retained>>,
    pending: Mutex<Vec<Pending>>,
    inventory: Arc<InventoryReads>,
    quarantined: AtomicBool,
    recovering: AtomicBool,
    overdue_idle: Mutex<Option<Instant>>,
    /// One closer at a time: a recovery pass or a handback's `release_all`.
    closing: Mutex<()>,
    build_until: Mutex<Option<Instant>>,
    jobs: Mutex<usize>,
    jobs_changed: Condvar,
    cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    #[cfg(test)]
    settling: Mutex<Option<mpsc::Sender<()>>>,
    #[cfg(test)]
    pub(in crate::engine) defer_next_transition: Mutex<Option<(Instant, mpsc::Sender<Instant>)>>,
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
    name: gst::glib::GString,
    element: gst::Element,
    microphone: Option<detached::Microphone>,
    since: Instant,
    panicked: bool,
    logged: bool,
    cameras: Vec<String>,
    /// What its camera reports, if it is known. Another camera can get the ID meanwhile.
    identity: Option<String>,
    // A retiring camera is not reopened in place; a new retention starts unset.
    last_closed: Option<bool>,
    check: Option<NullCheck>,
}

/// One native NULL check of a retained element, run on its own thread.
type NullCheck = Arc<(Mutex<Option<bool>>, Condvar)>;

/// What a camera is known by: its IDs, and the identity it reports.
pub(in crate::engine) struct CameraKeys {
    pub(in crate::engine) ids: Vec<String>,
    pub(in crate::engine) identity: Option<String>,
}

impl Retained {
    fn opened(&self, camera: &CameraKeys) -> bool {
        match (&self.identity, &camera.identity) {
            (Some(own), Some(asked)) => own == asked,
            _ => self.cameras.iter().any(|id| camera.ids.contains(id)),
        }
    }
}

#[derive(Debug)]
struct Pending {
    element: Option<gst::Element>,
    worker: Option<NativeWorker>,
}

#[derive(Debug)]
struct NativeWorker {
    done: Arc<Exited>,
    join: JoinHandle<()>,
}

/// Set once when a native worker's run ends, however it ends, with whether it
/// panicked: the run can end a moment before its thread exits.
#[derive(Debug, Default)]
struct Exited {
    set: Mutex<bool>,
    changed: Condvar,
    panicked: AtomicBool,
}

impl Exited {
    fn set(&self) {
        *self.set.lock() = true;
        self.changed.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.set.lock()
    }

    fn wait(&self) {
        let mut set = self.set.lock();
        self.changed.wait_while(&mut set, |set| !*set);
    }

    fn wait_until(&self, until: Instant) -> bool {
        let mut set = self.set.lock();
        self.changed.wait_while_until(&mut set, |set| !*set, until);
        *set
    }
}

impl NativeWorker {
    fn spawn(run: impl FnOnce() + Send + 'static) -> Self {
        struct Notify(Arc<Exited>);
        impl Drop for Notify {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.panicked.store(true, Ordering::Release);
                }
                self.0.set();
            }
        }
        let done = Arc::new(Exited::default());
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

    pub(in crate::engine) fn jobs_idle(&self) -> bool {
        *self.jobs.lock() == 0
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
        if self
            .elements
            .lock()
            .iter()
            .any(|held| &held.element == element)
        {
            return;
        }
        // Read before locking: the camera keys are never held across a native call.
        let cameras = opened_on(element);
        let name = element.name();
        let mut elements = self.elements.lock();
        if !elements.iter().any(|held| &held.element == element) {
            elements.push(Retained {
                name,
                element: element.clone(),
                microphone: None,
                since: Instant::now(),
                panicked: false,
                logged: false,
                cameras,
                identity: None,
                last_closed: None,
                check: None,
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
        #[cfg(test)]
        let deferred = self.defer_next_transition.lock().take();
        self.run_native(element, until, move |element| {
            #[cfg(test)]
            if let Some((resume, observed)) = deferred {
                std::thread::sleep(resume.saturating_duration_since(Instant::now()));
                observed.send(Instant::now()).unwrap();
            }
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
        let wait = until.saturating_duration_since(Instant::now());
        match receipt.recv_timeout(wait) {
            Ok(result) => worker.join.join().ok().map(|()| result),
            Err(_) => {
                drop(receipt);
                #[cfg(test)]
                self.timing.note_wait(
                    if Instant::now() >= until {
                        "native worker receipt deadline reached"
                    } else {
                        "native worker disconnected"
                    },
                    wait,
                );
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
        #[cfg(test)]
        let wait = self.close_wait.unwrap_or(RELEASE_WAIT);
        #[cfg(not(test))]
        let wait = RELEASE_WAIT;
        self.close_until(element, self.deadline(wait))
    }

    pub(in crate::engine) fn close_until(
        &self,
        element: &impl IsA<gst::Element>,
        until: Instant,
    ) -> bool {
        let root = element.upcast_ref();
        self.can_open();
        {
            let mut pending = self.pending.lock();
            if pending.iter().any(|job| job.element.as_ref() == Some(root)) {
                #[cfg(test)]
                self.timing.note("close pending on same element");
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
                #[cfg(test)]
                self.timing.note("close deferred behind predecessor");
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
        #[cfg(test)]
        self.timing.note(match settled {
            Some(true) => "NULL confirmed",
            Some(false) => "NULL unconfirmed",
            None => "NULL missing worker receipt",
        });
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
        let closed: Vec<gst::Element> = self
            .retained_elements()
            .into_iter()
            .filter(|element| element == root || element.has_as_ancestor(root))
            .collect();
        self.forget(&closed);
    }

    fn retained_elements(&self) -> Vec<gst::Element> {
        self.elements
            .lock()
            .iter()
            .map(|held| held.element.clone())
            .collect()
    }

    /// `released` keeps the last references, so none is dropped under the lock.
    pub(in crate::engine) fn forget(&self, released: &[gst::Element]) {
        self.elements
            .lock()
            .retain(|held| !released.contains(&held.element));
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

    /// `element`, if it is a camera whose close is not confirmed, is the one with `identity`.
    pub(in crate::engine) fn identify(&self, element: &gst::Element, identity: &Option<String>) {
        let mut elements = self.elements.lock();
        let camera = |held: &&mut Retained| held.element == *element && !held.cameras.is_empty();
        if let Some(held) = elements.iter_mut().find(camera) {
            held.identity.clone_from(identity);
        }
    }

    /// Whether an element this owner has not confirmed closed was opened on
    /// `camera`. Every unconfirmed close stays retained until it reaches NULL.
    pub(in crate::engine) fn holds(&self, camera: &CameraKeys) -> bool {
        let opened: Vec<_> = self
            .elements
            .lock()
            .iter()
            .filter(|held| held.opened(camera))
            .map(|held| (held.element.clone(), held.panicked))
            .collect();
        opened
            .iter()
            .any(|(element, panic)| *panic || self.running(element) || !at_null(element))
    }

    /// Whether an element opened on `camera` is not verified at NULL. The
    /// caller never reads native state: one check per element runs on its own
    /// thread and a parked one is never repeated. With no `wait` this answers
    /// from the last finished check; otherwise only a fresh one releases.
    pub(in crate::engine) fn retains(&self, camera: &CameraKeys, wait: Duration) -> bool {
        let mut checks = Vec::new();
        let mut start = Vec::new();
        for held in self
            .elements
            .lock()
            .iter_mut()
            .filter(|held| held.opened(camera))
        {
            if held.panicked {
                return true;
            }
            if let Some(check) = &held.check {
                let verdict = *check.0.lock();
                if let Some(closed) = verdict {
                    held.last_closed = Some(closed);
                } else {
                    checks.push((held.last_closed, Arc::clone(check)));
                    continue;
                }
            }
            let check = NullCheck::default();
            start.push((held.element.clone(), Arc::clone(&check)));
            checks.push((held.last_closed, Arc::clone(&check)));
            held.check = Some(check);
        }
        for (element, check) in start {
            let verdict = Arc::clone(&check);
            let started = std::thread::Builder::new()
                .name("capture-null-check".into())
                .spawn(move || {
                    *verdict.0.lock() = Some(at_null(&element));
                    verdict.1.notify_all();
                });
            if started.is_err() {
                *check.0.lock() = Some(false);
            }
        }
        let until = Instant::now() + wait;
        checks.into_iter().any(|(finished, check)| {
            let mut verdict = check.0.lock();
            check
                .1
                .wait_while_until(&mut verdict, |verdict| verdict.is_none(), until);
            let verdict = if wait.is_zero() {
                verdict.or(finished)
            } else {
                *verdict
            };
            verdict != Some(true)
        })
    }

    #[cfg(test)]
    pub(in crate::engine) fn settle(&self, until: Instant) -> bool {
        self.settle_with(None, |done| done.wait_until(until))
    }

    pub(in crate::engine) fn settle_probe(
        &self,
        probe: &gst::Pipeline,
        until: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        let only = self
            .build_deadline()
            .is_none()
            .then_some(probe.upcast_ref());
        self.settle_with(only, |done| {
            while Instant::now() < until && self.admit().is_ok() && !cancelled() {
                if done.wait_until(until.min(Instant::now() + Duration::from_millis(20))) {
                    return true;
                }
            }
            false
        })
    }

    fn settle_with(&self, probe: Option<&gst::Element>, wait: impl Fn(&Exited) -> bool) -> bool {
        #[cfg(test)]
        {
            let settling = self.settling.lock().take();
            if let Some(settling) = settling {
                let _ = settling.send(());
            }
        }
        let running: Vec<Arc<Exited>> = self
            .pending
            .lock()
            .iter()
            .filter(|job| probe.is_none() || job.element.as_ref() == probe)
            .filter_map(|job| job.worker.as_ref().map(|worker| Arc::clone(&worker.done)))
            .collect();
        if !running.iter().all(|done| wait(done)) {
            return false;
        }
        self.can_open()
            || (probe.is_some()
                && self.unrelated_free()
                && !self
                    .pending
                    .lock()
                    .iter()
                    .any(|job| job.element.as_ref() == probe))
    }

    /// Test seam: signalled when [`Self::settle`] starts waiting.
    #[cfg(test)]
    pub(in crate::engine) fn on_settle(&self, settling: mpsc::Sender<()>) {
        *self.settling.lock() = Some(settling);
    }

    pub(in crate::engine) fn can_open(&self) -> bool {
        let mut jobs = self.pending.lock();
        let mut index = 0;
        while let Some(job) = jobs.get_mut(index) {
            if let Some(worker) = &job.worker {
                if !worker.done.is_set() {
                    index += 1;
                    continue;
                }
                if worker.done.panicked.load(Ordering::Acquire) {
                    self.record_panic(job);
                    index += 1;
                    continue;
                }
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
        self.can_open();
        let until = self.deadline(RELEASE_WAIT);
        let mut stuck = Vec::new();
        self.pending.lock().retain_mut(|job| {
            let idle = job.worker.as_ref().is_none_or(|worker| {
                worker.done.is_set() && !worker.done.panicked.load(Ordering::Acquire)
            });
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

    /// Test seam: [`Self::wait_jobs`] until `until` at most, then whether none is left.
    #[cfg(test)]
    pub(in crate::engine) fn wait_jobs_until(&self, until: Instant) -> bool {
        let mut jobs = self.jobs.lock();
        self.jobs_changed
            .wait_while_until(&mut jobs, |jobs| *jobs != 0, until);
        *jobs == 0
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
        self.release_except(false)
    }

    fn release_except(&self, keep_devices: bool) -> bool {
        // A recovery pass in flight finishes first, and none starts meanwhile.
        let _closing = self.closing.lock();
        let skip = |element: &gst::Element| keep_devices && self.is_device(element);
        let workers_released = self.join_except(skip);
        // Closed in place, so `holds` sees each until it is confirmed NULL.
        let elements = self.retained_elements();
        // Parents were retained after their leaves; close from the outside in.
        let read_deadline = InventoryReads::deadline();
        for element in elements.iter().rev() {
            if !skip(element) && !at_null(element) {
                self.inventory.closing(element, read_deadline, request_null);
            }
        }
        // An unstarted parent can already be NULL while its READY leaf is not.
        let released: Vec<gst::Element> = self
            .retained_elements()
            .into_iter()
            .filter(|element| !skip(element))
            .filter(at_null)
            .collect();
        self.forget(&released);
        self.elements
            .lock()
            .iter()
            .all(|held| keep_devices && held.device())
            && workers_released
    }

    pub(in crate::engine) fn join_native(&self) -> bool {
        self.join_except(|_| false)
    }

    fn join_except(&self, skip: impl Fn(&gst::Element) -> bool) -> bool {
        let mut released = true;
        let pending: Vec<_> = self
            .pending
            .lock()
            .extract_if(.., |job| !job.element.as_ref().is_some_and(&skip))
            .collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A close's run ends a moment before its thread exits. The camera is free
    /// once the run has ended, so settling a slow close never reads that gap as
    /// an unconfirmed release.
    #[test]
    fn a_close_whose_run_has_ended_frees_the_camera_before_its_thread_exits() {
        let owner = CaptureRelease::default();
        let (exit, exiting) = mpsc::channel::<()>();
        let done = Arc::new(Exited::default());
        done.set();
        let join = std::thread::spawn(move || {
            let _ = exiting.recv();
        });
        owner.pending.lock().push(Pending {
            element: None,
            worker: Some(NativeWorker { done, join }),
        });

        assert!(owner.settle(Instant::now()), "the release is confirmed");
        exit.send(()).unwrap();
    }

    /// A close that panicked keeps the camera quarantined.
    #[test]
    fn a_close_that_panicked_keeps_the_camera_quarantined() {
        let owner = CaptureRelease::default();
        let worker = NativeWorker::spawn(|| panic!("injected close failure"));
        worker.done.wait();
        owner.pending.lock().push(Pending {
            element: None,
            worker: Some(worker),
        });

        assert!(
            !owner.settle(Instant::now()),
            "a panicked close is not confirmed"
        );
        assert!(!owner.can_open(), "the camera stays quarantined");
    }

    #[test]
    fn a_named_panicked_worker_never_releases_its_camera_or_blocks_a_peer() {
        gst::init().unwrap();
        let owner = CaptureRelease::default();
        let source = gst::ElementFactory::make("fakesrc")
            .name("capleg:/dev/video1:0")
            .build()
            .unwrap();
        owner.retain(&source);
        let worker = NativeWorker::spawn(|| panic!("injected named close failure"));
        worker.done.wait();
        owner.pending.lock().push(Pending {
            element: Some(source),
            worker: Some(worker),
        });
        owner.retry_unconfirmed();
        assert!(owner.hand_back());
        assert!(owner.unrelated_free());
        let camera = |id: &str| CameraKeys {
            ids: vec![id.into()],
            identity: None,
        };
        assert!(owner.holds(&camera("/dev/video1")));
        assert!(!owner.holds(&camera("/dev/video2")));
        assert!(owner.device_pending());
        *owner.build_until.lock() = Some(Instant::now() + RELEASE_WAIT);
        assert!(!owner.unrelated_free(), "a verified build owns all probes");
    }
}
