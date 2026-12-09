//! Failure-only diagnostics for the live camera-swap observers.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::time::Instant;

use super::*;
use cerastream_ipc::events::StreamEnd;
use cerastream_ipc::messages::StreamState;
use cerastream_ipc::start_attempt::StartAttemptId;

const EVENT_LIMIT: usize = 32;
const THREAD_LIMIT: usize = 32;
const WRITE_GRACE: Duration = Duration::from_millis(100);

pub(super) struct Checkpoint {
    engine: Arc<Engine>,
    stream: Value,
    started: Instant,
    events: VecDeque<Value>,
    dropped: usize,
    writer: Option<Writer>,
}

struct Writer {
    submit: SyncSender<Report>,
    done: Receiver<()>,
}

pub(super) struct TimeoutCheckpoint {
    writer: Writer,
    report: Option<Report>,
}

impl Drop for TimeoutCheckpoint {
    fn drop(&mut self) {
        // The unchanged expect has already called the panic hook by the time we unwind.
        let Some(report) = self.report.take() else {
            return;
        };
        if self.writer.submit.try_send(report).is_ok() {
            // Give healthy I/O a chance before Nextest's child exits; never join the writer.
            let _finished = self.writer.done.recv_timeout(WRITE_GRACE);
        }
    }
}

struct Report {
    deadline: &'static str,
    stream: Value,
    elapsed_us: u128,
    engine: Option<EngineSnapshot>,
    events: VecDeque<Value>,
    dropped: usize,
}

struct EngineSnapshot {
    state: StreamState,
    stream_id: Option<StartAttemptId>,
    session_installed: bool,
    vacant: bool,
    change_in_flight: bool,
    retirement_pending: bool,
    end_publication_pending: bool,
    last_end: Option<StreamEnd>,
}

impl EngineSnapshot {
    fn sample(engine: &Engine) -> Option<Self> {
        let inner = engine.inner.try_lock()?;
        Some(Self {
            state: inner.state,
            // Read only the ID; the Stop cause on the record has its own blocking lock.
            stream_id: inner.held_record().map(|record| record.id.clone()),
            session_installed: inner.session.is_some(),
            vacant: inner.vacant(),
            change_in_flight: inner.change_in_flight,
            retirement_pending: inner.retiring.is_some(),
            end_publication_pending: inner.stop_ledger.pending.is_some(),
            last_end: inner.last_end.clone(),
        })
    }

    fn as_json(&self) -> Value {
        json!({
            "state": self.state,
            "stream_id": self.stream_id,
            "session_installed": self.session_installed,
            "vacant": self.vacant,
            "change_in_flight": self.change_in_flight,
            "retirement_pending": self.retirement_pending,
            "end_publication_pending": self.end_publication_pending,
            "last_end": self.last_end,
        })
    }
}

impl Checkpoint {
    pub(super) fn new(engine: Arc<Engine>, stream: Value) -> Self {
        Self {
            engine,
            stream,
            started: Instant::now(),
            events: VecDeque::with_capacity(EVENT_LIMIT),
            dropped: 0,
            writer: None,
        }
    }

    pub(super) fn arm(&mut self) {
        let root = std::env::var_os("CERASTREAM_CAMERA_SWAP_CHECKPOINT_DIR")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        self.arm_at(root, || {});
    }

    pub(super) fn arm_at(&mut self, root: PathBuf, before_write: impl FnOnce() + Send + 'static) {
        let (submit, pending) = sync_channel::<Report>(1);
        let (finished, done) = sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("camera-swap-dump".into())
            .spawn(move || {
                if let Ok(report) = pending.recv() {
                    report.write(&root, before_write);
                    let _receiver = finished.try_send(());
                }
            });
        if worker.is_ok() {
            self.writer = Some(Writer { submit, done });
        }
    }

    pub(super) fn receive(&mut self, message: &Value) {
        if message["method"] != "event" {
            return;
        }
        let elapsed = self.started.elapsed();
        let event = &message["params"];
        if self.events.len() == EVENT_LIMIT {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        // Keep lifecycle coordinates, not full IPC payloads (error text and other details).
        self.events.push_back(json!({
            "elapsed_us": elapsed.as_micros(),
            "seq": event["seq"].as_u64(),
            "type": short(&event["type"]),
            "code": short(&event["code"]),
            "snapshot": event["snapshot"].as_bool(),
            "state": short(&event["state"]),
            "stream_id": short(&event["stream_id"]),
            "vacant": event["vacant"].as_bool(),
            "stop_cause": short(&event["stop_cause"]),
            "last_end_stream_id": short(&event["last_end"]["stream_id"]),
            "last_end_outcome": short(&event["last_end"]["outcome"]),
        }));
    }

    pub(super) fn on_timeout(&mut self, deadline: &'static str) -> Option<TimeoutCheckpoint> {
        let writer = self.writer.take()?;
        let report = Report {
            deadline,
            stream: std::mem::take(&mut self.stream),
            elapsed_us: self.started.elapsed().as_micros(),
            engine: EngineSnapshot::sample(&self.engine),
            events: std::mem::take(&mut self.events),
            dropped: self.dropped,
        };
        Some(TimeoutCheckpoint {
            report: Some(report),
            writer,
        })
    }
}

impl Report {
    fn write(self, root: &Path, before_write: impl FnOnce()) {
        let summary = json!({
            "deadline": self.deadline,
            "stream_id": self.stream,
            "elapsed_us": self.elapsed_us,
            "engine": self.engine.as_ref().map(EngineSnapshot::as_json),
            "engine_lock_busy": self.engine.is_none(),
            "last_event": self.events.back(),
            "events_kept": self.events.len(),
            "events_dropped": self.dropped,
        });
        let mut report = summary.clone();
        report["events"] = json!(self.events);
        report["threads"] = json!(thread_names());
        report["pid"] = json!(std::process::id());
        before_write();
        let location = match write_report(root, &report) {
            Ok(path) => path.display().to_string(),
            Err(err) => format!("write failed: {err}"),
        };
        let line = format!("camera-swap last_end checkpoint {location}: {summary}\n");
        // A stuck sink must not hold Rust's stderr lock across any other panic.
        let _closed_output = rustix::io::write(io::stderr(), line.as_bytes());
    }
}

fn write_report(root: &Path, report: &Value) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let dir = tempfile::Builder::new()
        .prefix("camera-swap-")
        .tempdir_in(root)?;
    let partial = dir.path().join("last-end.partial");
    let file = "last-end.json";
    fs::write(&partial, serde_json::to_vec_pretty(report)?)?;
    fs::rename(partial, dir.path().join(file))?;
    Ok(dir.keep().join(file))
}

fn short(field: &Value) -> Option<String> {
    field.as_str().map(|text| text.chars().take(96).collect())
}

fn thread_names() -> Option<Vec<Value>> {
    let tasks = fs::read_dir("/proc/self/task").ok()?;
    Some(
        tasks
            .take(THREAD_LIMIT)
            .filter_map(|task| {
                let task = task.ok()?;
                let tid = task.file_name().to_str()?.parse::<u32>().ok()?;
                let name = fs::read_to_string(task.path().join("comm")).ok()?;
                Some(json!({"tid": tid, "name": name.trim_end()}))
            })
            .collect(),
    )
}
