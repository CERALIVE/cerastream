//! Failure-only diagnostics for the live camera-swap observers.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use super::*;
use cerastream_ipc::events::StreamEnd;
use cerastream_ipc::messages::StreamState;
use cerastream_ipc::start_attempt::StartAttemptId;

const EVENT_LIMIT: usize = 32;
const THREAD_LIMIT: usize = 32;
// One static mailbox per libtest case. Only the owning test writes it, and the
// reporter only waits. On Linux the single initialization wakes via a futex,
// without a receiver-owned mutex or reference-counted teardown on unwind.
pub(super) struct Mailbox {
    claimed: AtomicBool,
    pending: OnceLock<Option<Report>>,
}

impl Mailbox {
    pub(super) const fn new() -> Self {
        Self {
            claimed: AtomicBool::new(false),
            pending: OnceLock::new(),
        }
    }
}

pub(super) struct Checkpoint {
    stream: Value,
    started: Instant,
    events: VecDeque<Value>,
    dropped: usize,
    mailbox: Option<&'static Mailbox>,
    armed: bool,
}

pub(super) struct TimeoutCheckpoint {
    mailbox: &'static Mailbox,
    report: Option<Report>,
}

impl Drop for TimeoutCheckpoint {
    fn drop(&mut self) {
        // The unchanged expect has already called the panic hook by the time we unwind.
        let _published = self.mailbox.pending.set(self.report.take());
    }
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        if let Some(mailbox) = self.mailbox.take() {
            let _cancelled = mailbox.pending.set(None);
        }
    }
}

struct Report {
    deadline: &'static str,
    stream: Value,
    events: VecDeque<Value>,
    dropped: usize,
}

pub(super) enum ReportStage {
    BeforeEngineUnlock,
    BeforeFileWrite,
    Finished,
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
    fn sample(engine: &Engine, stage: &impl Fn(ReportStage)) -> Option<Self> {
        let inner = engine.inner.try_lock()?;
        let snapshot = Self {
            state: inner.state,
            // Read only the ID; the Stop cause on the record has its own blocking lock.
            stream_id: inner.held_record().map(|record| record.id.clone()),
            session_installed: inner.session.is_some(),
            vacant: inner.vacant(),
            change_in_flight: inner.change_in_flight,
            retirement_pending: inner.retiring.is_some(),
            end_publication_pending: inner.stop_ledger.pending.is_some(),
            last_end: inner.last_end.clone(),
        };
        stage(ReportStage::BeforeEngineUnlock);
        drop(inner);
        Some(snapshot)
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
    pub(super) fn new(stream: Value) -> Self {
        Self {
            stream,
            started: Instant::now(),
            events: VecDeque::with_capacity(EVENT_LIMIT),
            dropped: 0,
            mailbox: None,
            armed: false,
        }
    }

    pub(super) fn prepare(&mut self, mailbox: &'static Mailbox, engine: Arc<Engine>) {
        let root = std::env::var_os("CERASTREAM_CAMERA_SWAP_CHECKPOINT_DIR")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        self.prepare_at(mailbox, engine, root, |_| {});
    }

    pub(super) fn prepare_at(
        &mut self,
        mailbox: &'static Mailbox,
        engine: Arc<Engine>,
        root: PathBuf,
        stage: impl Fn(ReportStage) + Send + 'static,
    ) {
        if mailbox.claimed.swap(true, Ordering::Relaxed) {
            return;
        }
        let started = self.started;
        let worker = std::thread::Builder::new()
            .name("camera-swap-dump".into())
            .spawn(move || {
                if let Some(report) = mailbox.pending.wait() {
                    let elapsed_us = started.elapsed().as_micros();
                    let snapshot = EngineSnapshot::sample(&engine, &stage);
                    report.write(&root, elapsed_us, snapshot.as_ref(), &stage);
                    stage(ReportStage::Finished);
                }
            });
        if worker.is_ok() {
            self.mailbox = Some(mailbox);
        }
    }

    pub(super) fn arm(&mut self) {
        self.armed = true;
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
        if !self.armed {
            return None;
        }
        let mailbox = self.mailbox.take()?;
        let report = Report {
            deadline,
            stream: std::mem::take(&mut self.stream),
            events: std::mem::take(&mut self.events),
            dropped: self.dropped,
        };
        Some(TimeoutCheckpoint {
            report: Some(report),
            mailbox,
        })
    }
}

impl Report {
    fn write(
        &self,
        root: &Path,
        elapsed_us: u128,
        engine: Option<&EngineSnapshot>,
        stage: &impl Fn(ReportStage),
    ) {
        let summary = json!({
            "deadline": self.deadline,
            "stream_id": self.stream,
            "elapsed_us": elapsed_us,
            "engine": engine.map(EngineSnapshot::as_json),
            "engine_lock_busy": engine.is_none(),
            "last_event": self.events.back(),
            "events_kept": self.events.len(),
            "events_dropped": self.dropped,
        });
        let mut report = summary.clone();
        report["events"] = json!(self.events);
        report["threads"] = json!(thread_names());
        report["pid"] = json!(std::process::id());
        stage(ReportStage::BeforeFileWrite);
        let result = write_report(root, &report);
        // libtest can hold the original panic in its capture buffer.
        if !std::env::args_os().any(|arg| arg == "--nocapture" || arg == "--no-capture")
            && std::env::var("RUST_TEST_NOCAPTURE").map_or(true, |value| value == "0")
        {
            return;
        }
        let location = match result {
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
