//! One coordinator owns V4L2 inventory; native opens only run on node workers.

use cerastream_core::sources::usb_attachment::UsbAttachment;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cerastream_core::sources::{
    any_degenerate, DeviceKind, DeviceRegistry, DiscoveredDevice, DvProbe,
};

use super::Engine;

mod node;
mod probe;
mod workers;
use node::{Attachment, Node};
use workers::{Answer, Entry, Job, Worker};

const POLL: Duration = Duration::from_millis(100);
const NATIVE_BOUND: Duration = Duration::from_millis(1200);
const TIMINGS_PERIOD: Duration = Duration::from_secs(1);
const MAX_WORKERS: usize = 32;

type Stop = Arc<(Mutex<bool>, Condvar)>;
type RefuseProbe = Arc<dyn Fn(&DiscoveredDevice) -> bool + Send + Sync>;

pub(crate) struct VideoDiscovery {
    stop: Stop,
    initial: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl VideoDiscovery {
    pub(crate) fn start(engine: &Arc<Engine>) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = Arc::clone(&stop);
        let refuse = admission(engine, &stop);
        let registry = engine.device_registry();
        let (ready, initial) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("video-discovery".into())
            .spawn(move || {
                run(
                    refuse,
                    &registry,
                    &flag,
                    ready,
                    node::enumerate,
                    workers::native_probe,
                );
            })?;
        Ok(Self {
            stop,
            initial,
            thread: Some(thread),
        })
    }

    pub(crate) fn wait_initial(&self, bound: Duration) -> bool {
        self.initial.recv_timeout(bound).is_ok()
    }
}

impl Drop for VideoDiscovery {
    fn drop(&mut self) {
        let (lock, wake) = &*self.stop;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_one();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                cerastream_core::jlog!(Error, "V4L2 discovery coordinator panicked");
            }
        }
    }
}

#[derive(Default)]
struct Discovery {
    rows: BTreeMap<String, Present>,
    workers: BTreeMap<ProbeKey, Worker>,
    /// Timed out physical devices can expose several video nodes. Do not
    /// move to the next node of the same camera once a native call wedges.
    expired: BTreeSet<ProbeKey>,
    pool_full: bool,
    #[cfg(test)]
    clock: Option<Instant>,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum ProbeKey {
    Usb(UsbAttachment),
    Node(Attachment),
}

impl ProbeKey {
    fn of(node: &Node) -> Self {
        match &node.row.usb_attachment {
            Some(usb) => Self::Usb(usb.clone()),
            None => Self::Node(node.attachment.clone()),
        }
    }
}

struct Present {
    listed: bool,
    node: Node,
    state: State,
}

enum State {
    New,
    Withheld,
    Retry(Instant),
    Done,
    Timings(Box<DiscoveredDevice>, Instant),
    Quarantined,
}

fn admission(engine: &Arc<Engine>, stop: &Stop) -> RefuseProbe {
    let stop = Arc::clone(stop);
    let owner = Arc::downgrade(engine);
    Arc::new(move |row| {
        *stop.0.lock().unwrap_or_else(PoisonError::into_inner)
            || owner
                .upgrade()
                .is_none_or(|owner| owner.camera_retained(row, Duration::ZERO))
    })
}

fn run(
    refuse: RefuseProbe,
    registry: &Mutex<DeviceRegistry>,
    stop: &Stop,
    ready: mpsc::SyncSender<()>,
    enumerate: impl Fn() -> std::io::Result<BTreeMap<String, Node>>,
    probe: impl Fn(Job, &Attachment, &Entry<'_>) -> Answer + Clone + Send + 'static,
) {
    let started = Instant::now();
    let debounce = registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .debounce();
    let mut discovery = Discovery::default();
    let mut settled_at = started + debounce;
    let mut ready = Some(ready);
    let mut enumeration_failed = false;
    loop {
        let now = Instant::now();
        match enumerate() {
            Ok(nodes) => {
                enumeration_failed = false;
                for id in discovery.reconcile(nodes) {
                    registry
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .observe_removed(&id, now);
                    settled_at = now + debounce;
                }
            }
            Err(error) if !enumeration_failed => {
                cerastream_core::jlog!(Warning, "V4L2 udev inventory: {error}");
                enumeration_failed = true;
            }
            Err(_) => {}
        }
        let (enriched, _) = discovery.collect(registry, now);
        if discovery.dispatch(registry, now, &refuse, probe.clone()) || enriched {
            settled_at = now + debounce;
        }
        DeviceRegistry::flush_shared(registry, now, DeviceKind::Video);
        if !enumeration_failed && now >= settled_at && discovery.initial_done() {
            if let Some(ready) = ready.take() {
                if ready.send(()).is_err() {
                    return;
                }
            }
        }
        let (lock, wake) = &**stop;
        let stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (stopped, _) = wake
            .wait_timeout_while(stopped, POLL, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        if *stopped {
            return;
        }
    }
}

impl Discovery {
    fn reconcile(&mut self, nodes: BTreeMap<String, Node>) -> Vec<String> {
        self.expired.retain(|key| match key {
            ProbeKey::Usb(old) => !nodes.values().any(|node| {
                node.row
                    .usb_attachment
                    .as_ref()
                    .is_some_and(|live| live.port == old.port && live != old)
            }),
            ProbeKey::Node(old) => nodes.values().any(|node| node.attachment == *old),
        });
        let mut removed = Vec::new();
        self.rows.retain(|id, present| {
            let current = nodes.get(id).is_some_and(|node| {
                node.attachment == present.node.attachment
                    && ProbeKey::of(node) == ProbeKey::of(&present.node)
            });
            if !current {
                removed.push(id.clone());
            }
            current
        });
        for (id, node) in nodes {
            self.rows
                .entry(id)
                .and_modify(|present| present.node = node.clone())
                .or_insert(Present {
                    listed: false,
                    node,
                    state: State::New,
                });
        }
        removed
    }

    fn collect(
        &mut self,
        registry: &Mutex<DeviceRegistry>,
        now: Instant,
    ) -> (bool, Vec<UsbAttachment>) {
        let mut expired_usb = Vec::new();
        let mut observed = false;
        let finished: Vec<_> = self
            .workers
            .iter_mut()
            .filter_map(|(key, worker)| {
                let result = worker.completed();
                let observed_at = match &result {
                    Some(Ok(done)) => done.at,
                    None | Some(Err(_)) => now,
                };
                if !worker.timeout_reported && worker.driver_timed_out(observed_at) {
                    worker.timeout_reported = true;
                    self.expired.insert(key.clone());
                    expire(registry, &worker.id, key, &mut self.rows, now);
                    if let ProbeKey::Usb(attachment) = key {
                        expired_usb.push(attachment.clone());
                    }
                }
                result.map(|result| (key.clone(), result))
            })
            .collect();
        for (key, result) in finished {
            let Some(worker) = self.workers.remove(&key) else {
                continue;
            };
            let id = worker.id;
            if worker.timeout_reported {
                // Retry only once the old worker has left the driver. A call
                // that never returns keeps every row of its device quarantined.
                self.expired.remove(&key);
                for present in self.rows.values_mut() {
                    if ProbeKey::of(&present.node) == key
                        && matches!(present.state, State::Quarantined)
                    {
                        present.state = State::Withheld;
                    }
                }
                continue;
            }
            let Some(present) = self
                .rows
                .get_mut(&id)
                .filter(|p| p.node.attachment == worker.attachment && ProbeKey::of(&p.node) == key)
            else {
                continue;
            };
            if matches!(present.state, State::Quarantined) {
                continue;
            }
            let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            match result.map(|completed| completed.answer) {
                Ok(Answer::Caps(Some(row))) => {
                    present.listed = true;
                    present.state = if any_degenerate(&row.caps_entries) {
                        State::Timings(row.clone(), now + TIMINGS_PERIOD)
                    } else {
                        State::Done
                    };
                    registry.observe_video(*row, now);
                    observed = true;
                }
                Ok(Answer::Timings(dv)) => {
                    if let State::Timings(_, due) = &mut present.state {
                        *due = now + TIMINGS_PERIOD;
                    }
                    if let Some(dv) = dv {
                        registry.update_dv_timings(&id, dv, now);
                    }
                }
                Ok(Answer::Caps(None) | Answer::Refused | Answer::Replaced) | Err(_) => {
                    if let State::Timings(_, due) = &mut present.state {
                        *due = now + TIMINGS_PERIOD;
                    } else {
                        present.state = State::Retry(now + TIMINGS_PERIOD);
                    }
                }
            }
        }
        (observed, expired_usb)
    }

    fn dispatch(
        &mut self,
        registry: &Mutex<DeviceRegistry>,
        now: Instant,
        refuse: &RefuseProbe,
        probe: impl Fn(Job, &Attachment, &Entry<'_>) -> Answer + Clone + Send + 'static,
    ) -> bool {
        let mut observed = false;
        let mut saturated = false;
        for (id, present) in &mut self.rows {
            let key = ProbeKey::of(&present.node);
            if self.expired.contains(&key) || self.workers.contains_key(&key) {
                continue;
            }
            let held = refuse(&present.node.row);
            match &present.state {
                State::New | State::Withheld | State::Retry(_) if held => {
                    observed |= list_unavailable(
                        &mut registry.lock().unwrap_or_else(PoisonError::into_inner),
                        present,
                        now,
                    );
                    present.state = State::Withheld;
                    continue;
                }
                State::New | State::Withheld => {}
                State::Retry(due) if now >= *due => {}
                State::Timings(_, due) if !held && now >= *due => {}
                State::Done | State::Retry(_) | State::Timings(..) | State::Quarantined => continue,
            }
            if self.workers.len() == MAX_WORKERS {
                saturated = true;
                continue;
            }
            let job = match &present.state {
                State::Timings(row, _) => Job::Timings(row.clone()),
                State::New | State::Withheld | State::Retry(_) => {
                    Job::Caps(Box::new(present.node.row.clone()))
                }
                State::Done | State::Quarantined => continue,
            };
            match Worker::spawn(
                workers::ProbeTarget {
                    attachment: present.node.attachment.clone(),
                    deadline: now + NATIVE_BOUND,
                    refuse: Arc::clone(refuse),
                    #[cfg(test)]
                    clock: self.clock,
                },
                job,
                probe.clone(),
            ) {
                Ok(worker) => {
                    self.workers.insert(key, worker);
                }
                Err(error) => {
                    present.state = State::Retry(now + TIMINGS_PERIOD);
                    cerastream_core::jlog!(Warning, "cannot start V4L2 probe for {id}: {error}");
                }
            }
        }
        if saturated && !self.pool_full {
            cerastream_core::jlog!(
                Warning,
                "V4L2 discovery worker limit reached; new cameras wait for an outstanding probe to return"
            );
        }
        self.pool_full = saturated;
        observed
    }

    fn initial_done(&self) -> bool {
        self.rows.values().all(|present| {
            !matches!(present.state, State::New)
                || self.expired.contains(&ProbeKey::of(&present.node))
        })
    }
}

fn expire(
    registry: &Mutex<DeviceRegistry>,
    id: &str,
    key: &ProbeKey,
    rows: &mut BTreeMap<String, Present>,
    now: Instant,
) {
    cerastream_core::jlog!(
        Warning,
        "V4L2 probe for {id} exceeded its deadline; quarantined"
    );
    let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
    for (id, present) in rows {
        if ProbeKey::of(&present.node) == *key {
            present.state = State::Quarantined;
            if !list_unavailable(&mut registry, present, now) {
                registry.update_dv_timings(id, DvProbe::Unsupported, now);
            }
        }
    }
}

fn list_unavailable(registry: &mut DeviceRegistry, present: &mut Present, now: Instant) -> bool {
    if present.listed || !present.node.capture {
        return false;
    }
    let mut row = present.node.row.clone();
    row.dv_timings = Some(DvProbe::Unsupported);
    registry.observe_video(row, now);
    present.listed = true;
    true
}

#[cfg(test)]
mod tests;
