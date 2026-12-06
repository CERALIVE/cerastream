//! One connection's task: a single `select!` loop over reading, dispatch,
//! hydration, the one writer, events, the stall limit and the close deadline.

use std::collections::VecDeque;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::time::Instant;
use tokio_util::codec::LinesCodecError;
use tracing::{debug, info, warn};

use super::call::{advertises_scoped_start, drive_inflight, next_event, InFlight};
use super::outbox::{encode_line, Outbox};
use super::requests::{hydrate, Hydration};
use super::subscription::Subscription;
use super::IpcServer;
use crate::codec::line_reader;
use crate::constants::MAX_LINE_BYTES;
use crate::engine::EngineControl;
use crate::events::EventEnvelope;
use crate::start_attempt::StartConnection;

const SCOPED_READ_AHEAD_LINES: usize = 64;

impl IpcServer {
    pub(super) async fn handle_connection(self, stream: UnixStream) {
        let (read_half, mut write) = stream.into_split();
        let mut framed = line_reader(read_half);

        let mut handshaked = false;
        let connection = StartConnection::next();
        // Drop the guard before the socket halves, so EOF at the peer also
        // orders cleanup of this connection's scoped work.
        let mut connection_close = ConnectionClose {
            engine: self.engine.as_ref(),
            connection,
            start_called: false,
        };
        let mut negotiated = None;
        let mut subscription = Subscription::default();
        let mut inflight: Option<InFlight<'_>> = None;
        let mut read_ahead = VecDeque::<String>::new();
        let mut queued_bytes = 0;
        let mut outbox = Outbox::default();
        let mut hydration: Option<Hydration> = None;

        debug!("connection opened");

        loop {
            let watch_close = inflight.as_ref().is_some_and(|call| call.scoped_start);
            // Dispatch remains serial, and a hydration is part of its subscribe, as in
            // base. Only scoped Start reads ahead: a queued Start must see EOF before
            // its reservation can be used. Reading never waits for the writer, only
            // for a backlog of replies the peer has not read.
            let reading = !outbox.closing()
                && (watch_close
                    || (inflight.is_none() && !outbox.hydrating() && !outbox.backlogged()));
            let stall = self
                .output_stall_limit
                .and_then(|limit| outbox.stall_deadline(limit));
            let close_by = outbox.close_deadline();
            tokio::select! {
                // In this order, the stall limit last: any ready arm, a ready write
                // included, wins over an expired deadline, and a Stop is read at once.
                biased;
                line = async {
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
                (call, outcome) = drive_inflight(&mut inflight) => {
                    if call.capabilities_call {
                        negotiated = advertises_scoped_start(&outcome).then_some(connection);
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
            // A closing connection finishes the output it owes, except that a pending
            // scoped Start ends with it at once, so its connection cleanup runs now.
            let scoped = inflight.as_ref().is_some_and(|call| call.scoped_start);
            if outbox.closing() && (scoped || (inflight.is_none() && outbox.drained())) {
                break;
            }
        }

        debug!("connection task finished");
    }
}

struct ConnectionClose<'a> {
    engine: &'a dyn EngineControl,
    connection: StartConnection,
    /// This connection handed the engine its identity (`prepare-start`, `start`,
    /// `start-verified`), so the engine may hold state keyed by it.
    start_called: bool,
}

impl Drop for ConnectionClose<'_> {
    fn drop(&mut self) {
        self.engine.connection_closed();
        // Any other connection's close takes no engine lock (review F3).
        if self.start_called {
            self.engine.start_connection_closed(self.connection);
        }
    }
}
