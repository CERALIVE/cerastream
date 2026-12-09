//! Failure-only diagnostics for the live camera-swap observers.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use tokio::time::Instant;

use super::*;

const EVENT_LIMIT: usize = 32;
const THREAD_LIMIT: usize = 32;

pub(super) struct Checkpoint {
    pub(super) armed: bool,
    engine: Arc<Engine>,
    stream: Value,
    pub(super) root: PathBuf,
    started: Instant,
    events: VecDeque<Value>,
    dropped: usize,
}

impl Checkpoint {
    pub(super) fn new(engine: Arc<Engine>, stream: Value) -> Self {
        Self {
            armed: false,
            engine,
            stream,
            root: std::env::var_os("CERASTREAM_CAMERA_SWAP_CHECKPOINT_DIR")
                .map_or_else(std::env::temp_dir, PathBuf::from),
            started: Instant::now(),
            events: VecDeque::with_capacity(EVENT_LIMIT),
            dropped: 0,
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

    pub(super) fn dump(&self, deadline: &str) {
        let elapsed = self.started.elapsed();
        // Never wait for a stall we are trying to diagnose or query the native graph.
        let engine = self.engine.inner.try_lock().map(|inner| {
            let (stream_id, stop_cause) = inner.current_stream().unzip();
            json!({
                "state": inner.state,
                "stream_id": stream_id,
                "stop_cause": stop_cause.flatten(),
                "session_installed": inner.session.is_some(),
                "vacant": inner.vacant(),
                "change_in_flight": inner.change_in_flight,
                "retirement_pending": inner.retiring.is_some(),
                "end_publication_pending": inner.stop_ledger.pending.is_some(),
                "last_end": inner.last_end,
            })
        });
        let summary = json!({
            "deadline": deadline,
            "stream_id": self.stream,
            "elapsed_us": elapsed.as_micros(),
            "engine": engine,
            "engine_lock_busy": engine.is_none(),
            "last_event": self.events.back(),
            "events_kept": self.events.len(),
            "events_dropped": self.dropped,
        });
        let mut report = summary.clone();
        report["events"] = json!(self.events);
        report["threads"] = json!(thread_names());
        report["pid"] = json!(std::process::id());
        let location = match self.write_report(&report) {
            Ok(path) => path.display().to_string(),
            Err(err) => format!("write failed: {err}"),
        };
        let _closed_output = writeln!(
            io::stderr(),
            "camera-swap last_end checkpoint {location}: {summary}"
        );
    }

    fn write_report(&self, report: &Value) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.root)?;
        let dir = tempfile::Builder::new()
            .prefix("camera-swap-")
            .tempdir_in(&self.root)?;
        let file = "last-end.json";
        fs::write(dir.path().join(file), serde_json::to_vec_pretty(report)?)?;
        // Keep the file through panic unwinding and Nextest's process timeout.
        Ok(dir.keep().join(file))
    }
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
