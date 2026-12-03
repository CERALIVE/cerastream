//! The JSON-RPC 2.0 / NDJSON control server over a Unix domain socket (ADR-0002).
//!
//! [`IpcServer`] accepts connections on `control.sock`, runs the mandatory `hello`
//! handshake, dispatches the eight v1 methods into an [`EngineControl`], and fans
//! `subscribe-events` notifications out of the shared [`EventBus`]. Each connection
//! is an independent task driven by a single `select!` loop that multiplexes
//! inbound requests and outbound events over the one write half — so writes never
//! interleave and a vanished or wedged client tears down only its own task, never
//! stalling another (ADR-0002 §6).

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio_util::codec::LinesCodecError;
use tracing::{debug, error, info, warn};

use crate::bus::{EventAudience, EventBus};
use crate::codec::{line_reader, parse_request, ParsedLine};
use crate::constants::{CONTROL_SOCKET_NAME, DEFAULT_IPC_DIR, IPC_DIR_ENV, MAX_LINE_BYTES};
use crate::dispatch::{handle_connected_method, Dispatch, DispatchError, HandshakeConfig};
use crate::engine::EngineControl;
use crate::error::{RpcErrorCode, PARSE_ERROR_NUMERIC, PROTOCOL_PARSE_ERROR};
use crate::events::EventEnvelope;
use crate::messages::EventTopic;
use crate::protocol::{ErrorResponse, Request, RequestId, Response};
use crate::start_attempt::StartConnection;

const SCOPED_READ_AHEAD_LINES: usize = 64;

/// Resolve the control-plane socket path, honoring the `CERASTREAM_IPC_DIR`
/// override (defaults to `/run/cerastream/control.sock` — ADR-0002 §3).
#[must_use]
pub fn control_socket_path() -> PathBuf {
    let dir = std::env::var(IPC_DIR_ENV).unwrap_or_else(|_| DEFAULT_IPC_DIR.to_owned());
    Path::new(&dir).join(CONTROL_SOCKET_NAME)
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
}

impl IpcServer {
    /// Build a server around an engine implementation and an explicit handshake config.
    #[must_use]
    pub fn new(engine: Arc<dyn EngineControl>, handshake: HandshakeConfig) -> Self {
        let _ = crate::instance_id();
        Self {
            engine,
            bus: EventBus::new(),
            handshake: Arc::new(handshake),
        }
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
            let conn = self.clone();
            tokio::spawn(async move {
                conn.handle_connection(stream).await;
            });
        }
    }

    async fn handle_connection(self, stream: UnixStream) {
        let (read_half, mut write) = stream.into_split();
        let mut framed = line_reader(read_half);

        let mut handshaked = false;
        let connection = StartConnection::next();
        // Drop the guard before the socket halves, so EOF at the peer also
        // orders cleanup of this connection's scoped work.
        let _connection_close = ConnectionClose {
            engine: self.engine.as_ref(),
            connection,
        };
        let mut negotiated = None;
        let mut subscription = Subscription::default();
        let mut inflight: Option<InFlight<'_>> = None;
        let mut read_ahead = VecDeque::<String>::new();
        let mut queued_bytes = 0;

        debug!("connection opened");

        loop {
            let watch_close = inflight.as_ref().is_some_and(|call| call.scoped_start);
            tokio::select! {
                // Dispatch remains serial. Only scoped Start reads ahead: a
                // queued Start must see EOF before its reservation can be used.
                line = async {
                    if !watch_close {
                        if let Some(raw) = read_ahead.pop_front() {
                            queued_bytes -= raw.len() + 1;
                            return Some(Ok(raw));
                        }
                    }
                    framed.next().await
                }, if inflight.is_none() || watch_close => {
                    match line {
                        None => {
                            info!("connection closed by peer");
                            break;
                        }
                        Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                            warn!("line exceeded the 1 MiB cap; closing connection (fatal framing error)");
                            break;
                        }
                        Some(Err(e)) => {
                            info!(error = %e, "read error; closing connection");
                            break;
                        }
                        Some(Ok(raw)) => {
                            if watch_close {
                                queued_bytes += raw.len() + 1;
                                if queued_bytes > MAX_LINE_BYTES + 1 || read_ahead.len() == SCOPED_READ_AHEAD_LINES {
                                    warn!("too much pipelined input during scoped Start; closing connection");
                                    break;
                                }
                                read_ahead.push_back(raw);
                                continue;
                            }
                            match self.begin_request(&raw, &mut write, handshaked, negotiated).await {
                                Err(()) => {
                                    info!("write failed (peer gone); closing connection");
                                    break;
                                }
                                Ok(started) => inflight = started,
                            }
                        }
                    }
                }
                (id, capabilities_call, outcome) = drive_inflight(&mut inflight) => {
                    if capabilities_call {
                        negotiated = advertises_scoped_start(&outcome).then_some(connection);
                    }
                    if self
                        .finish_request(id, outcome, &mut write, &mut handshaked, &mut subscription)
                        .await
                        .is_err()
                    {
                        info!("write failed (peer gone); closing connection");
                        break;
                    }
                }
                event = next_event(&mut subscription.receiver) => {
                    match event {
                        Some(Ok(envelope)) => {
                            if subscription.accepts(&envelope)
                                && !self.bus.is_fenced(&envelope)
                                && subscription.write_event(&mut write, &envelope).await.is_err()
                            {
                                info!("write failed pushing event (peer gone); closing connection");
                                break;
                            }
                        }
                        Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                            warn!(skipped, "subscriber lagged; some events dropped (will resync)");
                            if subscription.resync(&self, &mut write).await.is_err() {
                                info!("write failed resyncing a lagged subscriber; closing connection");
                                break;
                            }
                        }
                        Some(Err(broadcast::error::RecvError::Closed)) => {
                            subscription.receiver = None;
                        }
                        None => unreachable!("next_event only yields while subscribed"),
                    }
                }
            }
        }

        debug!("connection task finished");
    }

    /// Parse one inbound line and START its dispatch, without awaiting it.
    ///
    /// A malformed line is answered here and completes nothing (`Ok(None)`); a
    /// real request yields the pending call for the loop's own `select!` arm.
    /// `Err(())` means the write failed and the connection is finished.
    async fn begin_request(
        &self,
        raw: &str,
        write: &mut OwnedWriteHalf,
        handshaked: bool,
        negotiated: Option<StartConnection>,
    ) -> Result<Option<InFlight<'_>>, ()> {
        match parse_request(raw) {
            ParsedLine::Malformed(detail) => {
                debug!(%detail, "malformed line; replying with a recoverable parse error");
                let resp = ErrorResponse::protocol(
                    None,
                    PARSE_ERROR_NUMERIC,
                    PROTOCOL_PARSE_ERROR,
                    "Parse error",
                );
                write_line(write, &resp).await.map_err(|_| ())?;
                Ok(None)
            }
            ParsedLine::Request(req) => {
                let id = req.id.clone();
                let capabilities_call = req.method == "get-capabilities";
                let scoped_start = negotiated.is_some()
                    && matches!(req.method.as_str(), "start" | "start-verified")
                    && req
                        .params
                        .as_ref()
                        .is_some_and(|params| params.get("attempt_id").is_some());
                let fut = Box::pin(drive_request(
                    Arc::clone(&self.engine),
                    Arc::clone(&self.handshake),
                    handshaked,
                    negotiated,
                    *req,
                ));
                Ok(Some(InFlight {
                    id,
                    capabilities_call,
                    scoped_start,
                    fut,
                }))
            }
        }
    }

    /// Apply a completed dispatch: mutate the connection's handshake/subscription
    /// state and write the response. Runs on the loop, so writes stay serialized.
    async fn finish_request(
        &self,
        id: RequestId,
        outcome: Result<Dispatch, DispatchError>,
        write: &mut OwnedWriteHalf,
        handshaked: &mut bool,
        subscription: &mut Subscription,
    ) -> std::io::Result<()> {
        match outcome {
            Ok(Dispatch::Reply(value)) => write_line(write, &Response::new(id, value)).await,
            Ok(Dispatch::Handshake(value)) => {
                *handshaked = true;
                debug!("handshake complete");
                write_line(write, &Response::new(id, value)).await
            }
            Ok(Dispatch::Subscribe {
                result,
                topics: subscribed,
                status_snapshot,
                authority,
            }) => {
                let requested_mode = subscribed
                    .contains(&EventTopic::Status)
                    .then_some((status_snapshot, authority));
                if let (Some(current), Some(requested)) = (subscription.status_mode, requested_mode)
                {
                    if current != requested {
                        // An older client's conflict keeps today's exact reply.
                        let message = if current.1 || requested.1 {
                            "Changing status snapshot or authority mode requires a new connection"
                        } else {
                            "Changing status snapshot mode requires a new connection"
                        };
                        let error = ErrorResponse::application(
                            Some(id),
                            RpcErrorCode::ParamsInvalid,
                            message,
                            None,
                        );
                        return write_line(write, &error).await;
                    }
                }
                let (receiver, snapshot) = if authority {
                    // Join first so nothing after the engine's snapshot cut can
                    // be missed. The watermark filters any already queued status.
                    let receiver = self.bus.subscribe_authority();
                    (receiver, self.engine.authority_snapshot(&self.bus))
                } else if status_snapshot {
                    self.bus.subscribe_with_status()
                } else {
                    (self.bus.subscribe(), None)
                };
                *subscription = Subscription {
                    receiver: Some(receiver),
                    status_mode: requested_mode.or(subscription.status_mode),
                    status_snapshot: snapshot.is_some(),
                    authority: authority && snapshot.is_some(),
                    resync_floor: snapshot.as_ref().map_or(0, |frame| frame.authority_seq),
                    topics: subscribed,
                };
                debug!(
                    count = subscription.topics.len(),
                    "client subscribed to event topics"
                );
                write_line(write, &Response::new(id, result)).await?;
                if let Some(snapshot) = snapshot {
                    write_line(write, &subscription.numbered(snapshot)).await?;
                }
                // Hydrate a late audio-level subscriber with one snapshot so
                // it renders the correct meter state immediately, even if it
                // connected mid-handoff (ADR-0007 §8). Sent to THIS client
                // only (not the shared bus), after the subscribe reply.
                if subscription.topics.contains(&EventTopic::AudioLevel) {
                    if let Some(snapshot) = self.engine.audio_meter_snapshot().await {
                        let env = EventEnvelope::new(snapshot);
                        write_line(write, &env).await?;
                    }
                }
                Ok(())
            }
            Err(dispatch_err) => write_line(write, &dispatch_err.into_response(Some(id))).await,
        }
    }
}

#[derive(Default)]
struct Subscription {
    receiver: Option<broadcast::Receiver<Arc<EventEnvelope>>>,
    topics: Vec<EventTopic>,
    // The first status subscription fixes the mode (snapshot, authority) even if
    // topics change later, so one socket never mixes sequence spaces.
    status_mode: Option<(bool, bool)>,
    status_snapshot: bool,
    /// Receives lifecycle status frames only, and a fresh snapshot after a lag.
    authority: bool,
    /// After a lag resync, status frames older than the snapshot are skipped.
    resync_floor: u64,
}

impl Subscription {
    fn accepts(&self, event: &EventEnvelope) -> bool {
        let topic = event.params.topic();
        if !self.topics.contains(&topic) {
            return false;
        }
        if topic != EventTopic::Status {
            return true;
        }
        if self.authority {
            return event.lifecycle && event.authority_seq >= self.resync_floor;
        }
        event.audience != EventAudience::Authority
            && (!self.status_snapshot || event.audience == EventAudience::Everyone)
    }

    /// After a lag, an authority subscriber never misses a lifecycle fact: it
    /// gets the current lifecycle, then only newer frames. Others just resume.
    async fn resync(
        &mut self,
        server: &IpcServer,
        write: &mut OwnedWriteHalf,
    ) -> std::io::Result<()> {
        if !self.authority {
            return Ok(());
        }
        let Some(snapshot) = server.engine.authority_snapshot(&server.bus) else {
            return Ok(());
        };
        self.resync_floor = snapshot.authority_seq;
        write_line(write, &self.numbered(snapshot)).await
    }

    /// A snapshot in this subscription's numbering: an authority subscriber's
    /// watermark is its own order of lifecycle facts.
    fn numbered(&self, mut snapshot: EventEnvelope) -> EventEnvelope {
        if self.authority {
            snapshot.stamp_authority_capture_transition();
            snapshot.params.set_seq(snapshot.authority_seq);
        }
        snapshot
    }

    async fn write_event(
        &self,
        write: &mut OwnedWriteHalf,
        event: &EventEnvelope,
    ) -> std::io::Result<()> {
        if self.status_snapshot && event.params.topic() == EventTopic::Status {
            let mut opted_in = event.clone();
            let seq = if self.authority {
                opted_in.stamp_authority_capture_transition();
                event.authority_seq
            } else {
                event.params.seq()
            };
            opted_in.params.set_seq(seq.saturating_add(1));
            return write_line(write, &opted_in).await;
        }
        write_line(write, event).await
    }
}

struct ConnectionClose<'a> {
    engine: &'a dyn EngineControl,
    connection: StartConnection,
}

impl Drop for ConnectionClose<'_> {
    fn drop(&mut self) {
        self.engine.start_connection_closed(self.connection);
    }
}

/// The one dispatch a connection may have running, held so the connection's
/// `select!` can poll it as a peer of the event arm rather than awaiting it inside
/// the inbound arm.
struct InFlight<'a> {
    id: RequestId,
    capabilities_call: bool,
    scoped_start: bool,
    fut: Pin<Box<dyn Future<Output = Result<Dispatch, DispatchError>> + Send + 'a>>,
}

/// Drive the in-flight dispatch to completion; pends forever when there is none.
///
/// Cancellation-safe by construction, which is what makes it usable in a
/// `select!` beside the event arm: the boxed future lives in `inflight`, not in
/// this future, so losing a race merely stops polling it — no progress is lost
/// and no dispatch is ever started twice.
async fn drive_inflight<'a>(
    inflight: &mut Option<InFlight<'a>>,
) -> (RequestId, bool, Result<Dispatch, DispatchError>) {
    let outcome = match inflight.as_mut() {
        Some(entry) => entry.fut.as_mut().await,
        None => std::future::pending().await,
    };
    let request = inflight
        .take()
        .expect("an outcome implies the dispatch was present");
    (request.id, request.capabilities_call, outcome)
}

async fn drive_request(
    engine: Arc<dyn EngineControl>,
    handshake: Arc<HandshakeConfig>,
    handshaked: bool,
    negotiated: Option<StartConnection>,
    req: Request,
) -> Result<Dispatch, DispatchError> {
    let permit = if handshaked
        && matches!(
            req.method.as_str(),
            "start" | "start-verified" | "stop" | "cancel-start" | "change-config"
        ) {
        engine
            .lifecycle_permit()
            .map_err(crate::dispatch::engine_fail)?
    } else {
        None
    };
    let owned = permit.is_some();
    let dispatch = async move {
        let _permit = permit;
        handle_connected_method(
            engine.as_ref(),
            &handshake,
            handshaked,
            negotiated,
            &req.method,
            req.params,
        )
        .await
    };
    if owned {
        return tokio::spawn(dispatch).await.map_err(|error| {
            crate::dispatch::engine_fail(crate::error::EngineError::Internal(format!(
                "lifecycle task failed: {error}"
            )))
        })?;
    }
    dispatch.await
}

fn advertises_scoped_start(outcome: &Result<Dispatch, DispatchError>) -> bool {
    let Ok(Dispatch::Reply(value)) = outcome else {
        return false;
    };
    value["features"].as_array().is_some_and(|features| {
        features
            .iter()
            .any(|feature| feature == crate::constants::ATTEMPT_SCOPED_START_FEATURE)
    })
}

/// Await the next event while subscribed; pends forever when not subscribed so the
/// `select!` event arm is simply never ready until a `subscribe-events` lands.
async fn next_event(
    sub: &mut Option<broadcast::Receiver<Arc<EventEnvelope>>>,
) -> Option<Result<Arc<EventEnvelope>, broadcast::error::RecvError>> {
    match sub {
        Some(rx) => Some(rx.recv().await),
        None => std::future::pending().await,
    }
}

async fn write_line<T: serde::Serialize>(
    write: &mut OwnedWriteHalf,
    value: &T,
) -> std::io::Result<()> {
    let line = match serde_json::to_string(value) {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, "failed to serialize an outgoing message");
            return Err(std::io::Error::other(e));
        }
    };
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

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
