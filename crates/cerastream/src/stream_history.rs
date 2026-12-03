//! Best-effort history on the packaged StateDirectory, off all engine paths.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use cerastream_ipc::stream_history::{PreviousStream, StreamHistoryPublisher};
use cerastream_ipc::EventBus;
use tokio::sync::oneshot;

pub(crate) const READ_BUDGET: Duration = Duration::from_millis(250);
const DRAIN_BUDGET: Duration = Duration::from_millis(500);
const MAX_BYTES: usize = 4 * 1024;
const QUEUE_CAPACITY: usize = 64;

pub(crate) fn path() -> Option<PathBuf> {
    let dir = std::env::var("CERASTREAM_STATE_DIR")
        .ok()
        .or_else(|| {
            std::env::var("STATE_DIRECTORY")
                .ok()
                .and_then(|dirs| dirs.split(':').next().map(str::to_owned))
        })
        .unwrap_or_else(|| "/var/lib/cerastream".to_owned());
    (!dir.is_empty()).then(|| PathBuf::from(dir).join("last-stream.json"))
}

pub(crate) struct StartupHistory {
    received: oneshot::Receiver<PreviousStream>,
    deadline: Instant,
}

impl StartupHistory {
    /// Spend only the remaining startup budget, keeping a completed in-budget
    /// read even if other startup work has already used all that time.
    pub(crate) async fn resolve(mut self) -> Option<PreviousStream> {
        let record = match self.received.try_recv() {
            Ok(record) => record,
            Err(oneshot::error::TryRecvError::Empty) if Instant::now() < self.deadline => {
                tokio::time::timeout_at(self.deadline.into(), self.received)
                    .await
                    .ok()?
                    .ok()?
            }
            Err(_) => return None,
        };
        (record.instance_id != cerastream_ipc::instance_id()).then_some(record)
    }
}

pub(crate) fn start_read(path: PathBuf) -> Option<StartupHistory> {
    spawn_reader(path, Instant::now() + READ_BUDGET, read_record)
        .ok()
        .map(|(history, _detached)| history)
}

pub(crate) fn spawn_reader(
    path: PathBuf,
    deadline: Instant,
    read: impl FnOnce(&Path) -> io::Result<Option<PreviousStream>> + Send + 'static,
) -> io::Result<(StartupHistory, thread::JoinHandle<()>)> {
    let (result, received) = oneshot::channel();
    let reader = thread::Builder::new()
        .name("last-stream-read".into())
        .spawn(move || {
            // History must not contend with startup's synchronous journal writes.
            if let Ok(Some(record)) = read(&path) {
                if Instant::now() < deadline {
                    let _ = result.send(record);
                }
            }
        })?;
    Ok((StartupHistory { received, deadline }, reader))
}

pub(crate) fn read_record(path: &Path) -> io::Result<Option<PreviousStream>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a small regular file",
        ));
    }
    let mut bytes = Vec::with_capacity(MAX_BYTES + 1);
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record exceeds 4 KiB",
        ));
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(crate) fn replace_record(path: &Path, record: &PreviousStream) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing state directory"))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".last-stream-")
        .tempfile_in(dir)?;
    serde_json::to_writer(&mut temp, record)?;
    // The filesystem's page cache survives a process restart. No fsync guarantee.
    temp.persist(path).map(|_| ()).map_err(|error| error.error)
}

pub(crate) struct Writer(mpsc::Receiver<()>);

#[derive(Default)]
pub(crate) struct Diagnostic {
    pub(crate) dropped: u64,
    pub(crate) write_errors: u64,
    last_error: Option<io::Error>,
}

fn report_diagnostics(pending: mpsc::Receiver<Diagnostic>) -> io::Result<()> {
    // Journald's datagram socket shares neither the stderr lock nor its buffer.
    // If journald is absent or backed up, there is deliberately no stderr fallback.
    let journal = UnixDatagram::unbound()?;
    journal.set_nonblocking(true)?;
    while let Ok(report) = pending.recv() {
        let Diagnostic {
            dropped,
            write_errors,
            last_error,
        } = report;
        let detail = last_error.map_or_else(String::new, |error| format!(": {error}"));
        let entry = format!(
            "PRIORITY=4\nSYSLOG_IDENTIFIER=cerastream\n\
             MESSAGE=last-stream: {write_errors} write error(s), dropped {dropped} queued fact(s){detail}\n"
        );
        let _ = journal.send_to(entry.as_bytes(), "/run/systemd/journal/socket");
    }
    Ok(())
}

impl Writer {
    pub(crate) fn attach(bus: &EventBus, path: PathBuf) -> Option<Self> {
        let (publisher, writer, pending) =
            Self::spawn(path, QUEUE_CAPACITY, replace_record).ok()?;
        // Never join or flush the reporter, including when the writer drains.
        let _ = thread::Builder::new()
            .name("last-stream-log".into())
            .spawn(move || report_diagnostics(pending));
        bus.set_stream_history(publisher);
        Some(writer)
    }

    pub(crate) fn spawn(
        path: PathBuf,
        capacity: usize,
        mut replace: impl FnMut(&Path, &PreviousStream) -> io::Result<()> + Send + 'static,
    ) -> io::Result<(StreamHistoryPublisher, Self, mpsc::Receiver<Diagnostic>)> {
        let (queue, facts) = mpsc::sync_channel(capacity);
        let (done, drained) = mpsc::sync_channel(1);
        let (report, reports) = mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let drops = Arc::clone(&dropped);
        thread::Builder::new()
            .name("last-stream-write".into())
            .spawn(move || {
                let mut pending = Diagnostic::default();
                while let Ok(record) = facts.recv() {
                    if let Err(error) = replace(&path, &record) {
                        pending.write_errors += 1;
                        pending.last_error = Some(error);
                    }
                    pending.dropped += drops.swap(0, Ordering::Relaxed);
                    pending = if pending.dropped != 0 || pending.write_errors != 0 {
                        match report.try_send(pending) {
                            Ok(()) => Diagnostic::default(),
                            Err(
                                mpsc::TrySendError::Full(update)
                                | mpsc::TrySendError::Disconnected(update),
                            ) => update,
                        }
                    } else {
                        pending
                    };
                }
                let _ = done.send(());
            })?;
        Ok((
            StreamHistoryPublisher::new(queue, dropped),
            Self(drained),
            reports,
        ))
    }

    pub(crate) fn finish(self, bus: &EventBus) {
        self.drain(bus, DRAIN_BUDGET);
    }

    pub(crate) fn drain(self, bus: &EventBus, budget: Duration) -> bool {
        bus.close_stream_history();
        self.0.recv_timeout(budget).is_ok()
    }
}
