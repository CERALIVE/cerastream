//! One connection's task: a single `select!` loop over reading, dispatch,
//! hydration, the one writer, events, the stall limit and the close deadline.

use std::collections::VecDeque;

use futures::stream::FuturesUnordered;
use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::time::Instant;
use tokio_util::codec::LinesCodecError;
use tracing::{debug, info, warn};

use super::call::{drive_inflight, next_event, InFlight, Waiting};
use super::outbox::{encode_line, Outbox};
use super::requests::{hydrate, Hydration};
use super::subscription::Subscription;
use super::IpcServer;
use crate::codec::line_reader;
use crate::constants::{ATTEMPT_SCOPED_START_FEATURE, MAX_LINE_BYTES, PREPARE_START_FENCE_FEATURE};
use crate::dispatch::{Dispatch, DispatchError};
use crate::engine::EngineControl;
use crate::events::EventEnvelope;
use crate::start_attempt::{PrepareHandle, StartConnection};

const SCOPED_READ_AHEAD_LINES: usize = 64;

impl IpcServer {
    pub(super) async fn handle_connection(self, stream: UnixStream, connection: StartConnection) {
        let (read_half, mut write) = stream.into_split();
        let mut framed = line_reader(read_half);

        let mut handshaked = false;
        // Drop the guard before the socket halves, so EOF at the peer also
        // orders cleanup of this connection's scoped work.
        let mut connection_close = ConnectionClose {
            engine: self.engine.as_ref(),
            connection,
            issued: None,
            start_called: false,
        };
        let mut negotiated = None;
        let mut subscription = Subscription::default();
        let mut inflight: Option<InFlight<'_>> = None;
        let mut waiting = FuturesUnordered::<Waiting<'_>>::new();
        let mut read_ahead = VecDeque::<String>::new();
        let mut queued_bytes = 0;
        let mut outbox = Outbox::default();
        let mut hydration: Option<Hydration> = None;

        debug!("connection opened");

        loop {
            let watch_close = inflight.as_ref().is_some_and(|call| call.watch_close);
            let switching = inflight
                .as_ref()
                .and_then(|entry| entry.call.switch.clone());
            // Dispatch remains serial, and a hydration is part of its subscribe, as in
            // base. Prepare and scoped Start read ahead so EOF can revoke a
            // reservation before insertion or use. A switch that waits for its picture
            // steps aside. Reading waits only for a backlog of replies the peer has not read.
            let reading = !outbox.closing()
                && (watch_close
                    || ((inflight.is_none() || switching.is_some())
                        && !outbox.hydrating()
                        && !outbox.backlogged()));
            let stall = self
                .output_stall_limit
                .and_then(|limit| outbox.stall_deadline(limit));
            let close_by = outbox.close_deadline();
            tokio::select! {
                // In this order, the stall limit last: any ready arm, a ready write
                // included, wins over an expired deadline, and a Stop is read at once.
                biased;
                line = async {
                    if let Some(input) = &switching {
                        self.overtakes_switch(input).await;
                    }
                    if !watch_close {
                        if let Some(raw) = read_ahead.pop_front() {
                            queued_bytes -= raw.len() + 1;
                            return Some(Ok(raw));
                        }
                    }
                    framed.next().await
                }, if reading => {
                    match line {
                        None => {
                            info!("peer closed its write side");
                            outbox.close();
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
                            waiting.extend(inflight.take().map(InFlight::step_aside));
                            match self.begin_request(&raw, &mut outbox, handshaked, negotiated) {
                                Ok(started) => {
                                    // Marked before the call is first polled.
                                    connection_close.start_called |=
                                        started.as_ref().is_some_and(|call| call.start_call);
                                    inflight = started;
                                }
                                Err(()) => break,
                            }
                        }
                    }
                }
                (call, mut outcome) = drive_inflight(&mut inflight, &mut waiting) => {
                    if call.capabilities_call {
                        negotiated = connection_close.negotiate(&mut outcome);
                    }
                    if self
                        .finish_request(call, outcome, &mut outbox, &mut handshaked, &mut subscription, &mut hydration)
                        .is_err()
                    {
                        break;
                    }
                }
                // As in base, the engine is asked only once every line before it
                // (an older line, the subscribe reply, its snapshot) is written.
                reading = hydrate(&mut hydration), if outbox.drained() => {
                    let encoded = reading.map(|event| encode_line(&EventEnvelope::new(event)));
                    let Ok(line) = encoded.transpose() else {
                        break;
                    };
                    outbox.hydrated(line);
                }
                written = write.write(outbox.unwritten()), if outbox.is_writing() => {
                    match written {
                        Ok(n) if n > 0 => outbox.advance(n),
                        _ => {
                            info!("write failed (peer gone); closing connection");
                            break;
                        }
                    }
                }
                event = next_event(&mut subscription.receiver), if outbox.may_start_optional() => {
                    if self.on_event(event, &mut outbox, &mut subscription).is_err() {
                        break;
                    }
                }
                () = tokio::time::sleep_until(stall.unwrap_or_else(Instant::now)), if stall.is_some() => {
                    // A connection failure: whatever the Stop decided stands.
                    warn!("peer read nothing while a Stop reply was owed; closing connection");
                    break;
                }
                () = tokio::time::sleep_until(close_by.unwrap_or_else(Instant::now)), if close_by.is_some() => {
                    warn!("closing connection did not send what it owed in time; closing now");
                    break;
                }
            }
            if self.pump(&mut outbox, &mut subscription).is_err() {
                break;
            }
            // Revoke pending scoped work immediately on close. Otherwise drain what we owe.
            let scoped = inflight.as_ref().is_some_and(|call| call.watch_close);
            let served = inflight.is_none() && waiting.is_empty();
            if outbox.closing() && (scoped || (served && outbox.drained())) {
                break;
            }
        }

        debug!("connection task finished");
    }

    /// Let the running switch go first. Only one that then waits for its picture is
    /// overtaken, by a newer choice or a Stop: for any other this never returns.
    async fn overtakes_switch(&self, input: &str) {
        tokio::task::yield_now().await;
        if !self.engine.switch_waiting(input) {
            std::future::pending::<()>().await;
        }
    }
}

struct ConnectionClose<'a> {
    engine: &'a dyn EngineControl,
    connection: StartConnection,
    /// Retain first issuance even after the engine has forgotten a spent handle.
    issued: Option<PrepareHandle>,
    /// This connection handed the engine its identity (`prepare-start`, `start`,
    /// `start-verified`), so the engine may hold state keyed by it.
    start_called: bool,
}

impl ConnectionClose<'_> {
    fn negotiate(
        &mut self,
        outcome: &mut Result<Dispatch, DispatchError>,
    ) -> Option<StartConnection> {
        let Ok(Dispatch::Reply(value)) = outcome else {
            return None;
        };
        let features = value["features"].as_array()?;
        if !features.iter().any(|f| f == ATTEMPT_SCOPED_START_FEATURE) {
            return None;
        }
        if features.iter().any(|f| f == PREPARE_START_FENCE_FEATURE) {
            let handle = self.engine.prepare_handle(self.connection, self.issued);
            self.issued = self.issued.or(handle);
            value["prepare_handle"] = serde_json::json!(handle);
        }
        Some(self.connection)
    }
}

impl Drop for ConnectionClose<'_> {
    fn drop(&mut self) {
        self.engine.connection_closed();
        // Any other connection's close takes no engine lock (review F3).
        if self.start_called || self.issued.is_some() {
            self.engine.start_connection_closed(self.connection);
        }
    }
}
