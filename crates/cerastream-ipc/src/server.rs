//! The JSON-RPC 2.0 / NDJSON control server over a Unix domain socket (ADR-0002).
//!
//! [`IpcServer`] accepts connections on `control.sock`, runs the mandatory `hello`
//! handshake, dispatches the eight v1 methods into an [`EngineControl`], and fans
//! `subscribe-events` notifications out of the shared [`EventBus`]. Each connection
//! is an independent task driven by a single `select!` loop that multiplexes
//! inbound requests and outbound events over the one write half — so writes never
//! interleave and a vanished or wedged client tears down only its own task, never
//! stalling another (ADR-0002 §6). A line once started is finished before the next
//! begins while reading and dispatch go on; a parsed `stop` holds back new event
//! lines so its reply follows the line already going out.

mod call;
mod connection;
mod events;
mod outbox;
mod requests;
mod subscription;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UnixListener;
use tracing::{error, info, warn};

use crate::bus::EventBus;
use crate::constants::{CONTROL_SOCKET_NAME, DEFAULT_IPC_DIR, IPC_DIR_ENV};
use crate::dispatch::HandshakeConfig;
use crate::engine::EngineControl;
use crate::start_attempt::StartConnection;

/// Resolve the control socket under a nonempty `CERASTREAM_IPC_DIR` or
/// default to `/run/cerastream/control.sock` (ADR-0002 §3).
#[must_use]
pub fn control_socket_path() -> PathBuf {
    control_socket_in(std::env::var(IPC_DIR_ENV).as_deref().ok())
}

fn control_socket_in(dir: Option<&str>) -> PathBuf {
    let dir = dir.filter(|dir| !dir.is_empty()).unwrap_or(DEFAULT_IPC_DIR);
    Path::new(dir).join(CONTROL_SOCKET_NAME)
}

/// Whether binding had to clear a leftover socket file at the target path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleSocket {
    /// A socket file from a previous instance was present and was removed.
    Replaced,
    /// The path was clean — no prior socket file to clear.
    Absent,
}

/// Remove a leftover control-socket file so a fresh `UnixListener` can bind. A
/// previous instance that crashed, was `SIGKILL`ed, or stopped uncleanly leaves
/// the socket inode behind; without removing it `bind` fails with `AddrInUse`. The
/// return value distinguishes a crash-recovery bind ([`StaleSocket::Replaced`])
/// from a clean first bind ([`StaleSocket::Absent`]) for observability.
fn clear_stale_socket(path: &Path) -> std::io::Result<StaleSocket> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(StaleSocket::Replaced),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StaleSocket::Absent),
        Err(e) => Err(e),
    }
}

/// Bind a `UnixListener` at `path`, creating the parent dir and clearing any stale
/// socket file first (systemd provisions the dir in production; this keeps dev/test
/// self-serving). The caller owns permissions.
///
/// Failures are classified in the log so an operator (and CeraUI's error taxonomy)
/// can tell a stale-socket replacement from a hard bind failure: a replaced stale
/// socket logs at `warn` (expected on crash-recovery restart), a failed clear or
/// bind logs at `error` with the underlying `io::Error`.
pub fn bind_at(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match clear_stale_socket(path) {
        Ok(StaleSocket::Replaced) => {
            warn!(
                path = %path.display(),
                "replaced a stale control socket left by a previous instance"
            );
        }
        Ok(StaleSocket::Absent) => {}
        Err(e) => {
            error!(path = %path.display(), error = %e, "failed to clear a stale control socket before bind");
            return Err(e);
        }
    }
    match UnixListener::bind(path) {
        Ok(listener) => {
            info!(path = %path.display(), "bound control socket");
            Ok(listener)
        }
        Err(e) => {
            error!(path = %path.display(), error = %e, "failed to bind control socket");
            Err(e)
        }
    }
}

/// The control server. Cheaply cloneable (everything is behind `Arc`); clone it to
/// move into an accept task while retaining the [`EventBus`] handle.
#[derive(Clone)]
pub struct IpcServer {
    engine: Arc<dyn EngineControl>,
    bus: EventBus,
    handshake: Arc<HandshakeConfig>,
    output_stall_limit: Option<Duration>,
}

impl IpcServer {
    /// Build a server around an engine implementation and an explicit handshake config.
    #[must_use]
    pub fn new(engine: Arc<dyn EngineControl>, handshake: HandshakeConfig) -> Self {
        let _ = crate::instance_id();
        Arc::clone(&engine).serving();
        Self {
            engine,
            bus: EventBus::new(),
            handshake: Arc::new(handshake),
            output_stall_limit: None,
        }
    }

    /// Close a connection whose peer reads nothing for `limit` while a Stop's reply
    /// is owed to it. That is a connection failure; the Stop's own outcome stands.
    #[must_use]
    pub fn with_output_stall_limit(mut self, limit: Duration) -> Self {
        self.output_stall_limit = Some(limit);
        self
    }

    /// The stall limit set by [`Self::with_output_stall_limit`], if any.
    #[must_use]
    pub fn output_stall_limit(&self) -> Option<Duration> {
        self.output_stall_limit
    }

    /// Build a server with the default handshake (`cerastream-ipc/1` + this crate's
    /// schema/engine versions).
    #[must_use]
    pub fn with_default_handshake(engine: Arc<dyn EngineControl>) -> Self {
        Self::new(engine, HandshakeConfig::default())
    }

    /// A clone of the event bus the engine publishes runtime events through.
    #[must_use]
    pub fn event_bus(&self) -> EventBus {
        self.bus.clone()
    }

    /// Accept and serve connections until `listener` errors. Each accepted
    /// connection runs concurrently in its own task.
    pub async fn serve(self, listener: UnixListener) -> std::io::Result<()> {
        info!("cerastream-ipc control server accepting connections");
        loop {
            let (stream, _addr) = listener.accept().await?;
            let Some(connection) = StartConnection::next() else {
                warn!("could not allocate a unique connection identity");
                continue;
            };
            let conn = self.clone();
            tokio::spawn(async move {
                conn.handle_connection(stream, connection).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[test]
    fn control_socket_uses_only_nonempty_overrides() {
        for (dir, expected) in [
            (None, "/run/cerastream/control.sock"),
            (Some(""), "/run/cerastream/control.sock"),
            (Some("/run/custom"), "/run/custom/control.sock"),
        ] {
            assert_eq!(control_socket_in(dir), Path::new(expected), "dir={dir:?}");
        }
    }

    #[test]
    fn control_socket_path_honors_env_override() {
        // SAFETY: single-threaded unit test; no other thread reads the env here.
        unsafe {
            std::env::set_var(IPC_DIR_ENV, "/tmp/cerastream-test-xyz");
        }
        let p = control_socket_path();
        assert_eq!(p, PathBuf::from("/tmp/cerastream-test-xyz/control.sock"));
        unsafe {
            std::env::remove_var(IPC_DIR_ENV);
        }
        assert_eq!(
            control_socket_path(),
            PathBuf::from("/run/cerastream/control.sock")
        );
    }

    fn unique_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "cerastream-ipc-{tag}-{}-{:p}",
            std::process::id(),
            &tag
        ));
        std::fs::create_dir_all(&base).expect("create temp dir");
        base
    }

    #[test]
    fn clear_stale_socket_reports_replaced_when_a_file_is_present() {
        let dir = unique_dir("stale-present");
        let path = dir.join("control.sock");
        std::fs::write(&path, b"").expect("plant stale socket file");
        assert_eq!(
            clear_stale_socket(&path).expect("clear"),
            StaleSocket::Replaced
        );
        assert!(!path.exists(), "the stale file must be gone after clearing");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clear_stale_socket_reports_absent_on_a_clean_path() {
        let dir = unique_dir("stale-absent");
        let path = dir.join("control.sock");
        assert_eq!(
            clear_stale_socket(&path).expect("clear"),
            StaleSocket::Absent
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A `MakeWriter` backed by a shared buffer so a test can read what `tracing`
    /// emitted inside a `with_default` scope.
    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for BufWriter {
        type Writer = BufWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test]
    async fn bind_at_replaces_a_planted_stale_socket_and_logs_it() {
        let dir = unique_dir("bind-stale");
        let path = dir.join("control.sock");

        // Plant a real stale socket inode: std's UnixListener does not unlink on
        // drop, so binding then dropping leaves the socket file behind — exactly
        // the crash/SIGKILL leftover a restart must recover from.
        {
            let _leftover = UnixListener::bind(&path).expect("plant stale socket");
        }
        assert!(path.exists(), "planted stale socket must be present");

        let buf = BufWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();

        let listener = tracing::subscriber::with_default(subscriber, || {
            bind_at(&path).expect("bind must recover from a stale socket")
        });
        drop(listener);

        let logs = String::from_utf8(buf.0.lock().unwrap().clone()).expect("utf8 logs");
        assert!(
            logs.contains("replaced a stale control socket"),
            "expected the stale-replacement warning; got: {logs}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
