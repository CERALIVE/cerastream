//! A connection's single writer state (ADR-0002 §6).
//!
//! A started line is finished before another begins (or the connection closes),
//! so no NDJSON line is ever cut short, and the reader and dispatch keep running
//! while it goes out. Events stay in the bus ring until their line starts, so the
//! ring remains the connection's only event queue.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tracing::error;

use crate::constants::MAX_LINE_BYTES;
use crate::events::EventEnvelope;

/// Queued reply bytes at which the connection stops reading requests until its
/// peer reads: one inbound line's worth. The line in progress is not counted, so
/// a Stop can still be read and answered behind a line the peer has not finished.
const MAX_QUEUED_REPLY_BYTES: usize = MAX_LINE_BYTES;

/// How long a closing connection may take to send what it owes before it closes
/// anyway, from its first close. A fixed number documented on the wire, not an
/// engine budget: a request still running at a lag or resubscribe close can take
/// longer than this, and then gets no reply.
const CLOSE_DRAIN_LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Outbox {
    line: Vec<u8>,
    written: usize,
    /// The line going out is a Stop's reply.
    replying_stop: bool,
    /// Encoded replies in dispatch order; `true` marks a Stop's.
    replies: VecDeque<(Vec<u8>, bool)>,
    queued_bytes: usize,
    /// Stops parsed whose replies have not started. While any is owed no optional
    /// line may start, so each such reply goes out right after the lines ahead of it.
    stops_owed: usize,
    progress_at: Option<Instant>,
    /// When a Stop's reply became owed with none owed before; cleared once none is.
    stop_since: Option<Instant>,
    /// An audio-level subscriber's hydration is still being read from the engine:
    /// no request is read and no event line starts until its line is queued.
    hydrating: bool,
    /// Once the connection is closing: when it closes even if it still owes output.
    /// It reads no more requests and starts no event line meanwhile.
    close_by: Option<Instant>,
    /// While a `set-meter-targets` reply is owed: the `audio-level` fence count
    /// when that call was dispatched.
    retarget: Option<u64>,
    /// A level published after that call's fence, held until its reply is queued;
    /// no event line starts before it (ADR-0007, retarget cut). It belongs to the
    /// subscription that received it: a later fence withholds it when it would
    /// start, and a successful resubscribe drops it with the old ring.
    held: Option<Arc<EventEnvelope>>,
}

impl Outbox {
    pub(super) fn is_writing(&self) -> bool {
        !self.line.is_empty()
    }

    pub(super) fn unwritten(&self) -> &[u8] {
        &self.line[self.written..]
    }

    /// Whether an event or resync line may start now.
    pub(super) fn may_start_optional(&self) -> bool {
        !self.closing()
            && !self.hydrating
            && !self.is_writing()
            && self.replies.is_empty()
            && self.stops_owed == 0
            && self.held.is_none()
    }

    /// A `set-meter-targets` was dispatched after `fences` `audio-level` fences.
    pub(super) fn begin_retarget(&mut self, fences: u64) {
        self.retarget = Some(fences);
    }

    /// The dispatched request completed; its reply is queued ahead of a held line.
    pub(super) fn end_retarget(&mut self) {
        self.retarget = None;
    }

    /// An accepted, unfenced event, with the `audio-level` fence count read before
    /// its fence check if it is a level. While a retarget's reply is owed and a
    /// fence was set since the call was dispatched, the level was published after
    /// the change: hold it.
    pub(super) fn defer(
        &mut self,
        envelope: Arc<EventEnvelope>,
        level_fences: Option<u64>,
    ) -> Option<Arc<EventEnvelope>> {
        if level_fences.is_some_and(|fences| self.retarget.is_some_and(|at| at != fences)) {
            self.held = Some(envelope);
            return None;
        }
        Some(envelope)
    }

    /// The held level, once its retarget's reply is queued and an optional line
    /// may start in its place.
    pub(super) fn take_held(&mut self) -> Option<Arc<EventEnvelope>> {
        if self.retarget.is_some() || self.closing() || self.hydrating || self.stops_owed > 0 {
            return None;
        }
        self.held.take()
    }

    /// The subscription that received the held level was replaced.
    pub(super) fn forget_held(&mut self) {
        self.held = None;
    }

    pub(super) fn backlogged(&self) -> bool {
        self.queued_bytes >= MAX_QUEUED_REPLY_BYTES
    }

    pub(super) fn hydrating(&self) -> bool {
        self.hydrating
    }

    pub(super) fn close(&mut self) {
        self.close_by
            .get_or_insert_with(|| Instant::now() + CLOSE_DRAIN_LIMIT);
    }

    pub(super) fn closing(&self) -> bool {
        self.close_by.is_some()
    }

    pub(super) fn close_deadline(&self) -> Option<Instant> {
        self.close_by
    }

    pub(super) fn drained(&self) -> bool {
        !self.is_writing() && self.replies.is_empty()
    }

    fn owes_stop(&self) -> bool {
        self.replying_stop || self.stops_owed > 0
    }

    /// A `stop` was parsed: hold optional lines until its reply starts.
    pub(super) fn hold_for_stop(&mut self) {
        if !self.owes_stop() {
            self.stop_since = Some(Instant::now());
        }
        self.stops_owed += 1;
    }

    pub(super) fn reply(&mut self, line: Vec<u8>, ends_stop: bool) {
        self.queued_bytes += line.len();
        self.replies.push_back((line, ends_stop));
    }

    pub(super) fn await_hydration(&mut self) {
        self.hydrating = true;
    }

    /// The hydration's engine call returned: queue its line, if it had a reading.
    pub(super) fn hydrated(&mut self, line: Option<Vec<u8>>) {
        self.hydrating = false;
        if let Some(line) = line {
            self.reply(line, false);
        }
    }

    pub(super) fn start_reply(&mut self) -> bool {
        let Some((line, ends_stop)) = self.replies.pop_front() else {
            return false;
        };
        self.queued_bytes -= line.len();
        self.start(line);
        if ends_stop {
            self.stops_owed -= 1;
            self.replying_stop = true;
        }
        true
    }

    pub(super) fn start(&mut self, line: Vec<u8>) {
        self.line = line;
        self.written = 0;
        self.replying_stop = false;
        self.progress_at = Some(Instant::now());
    }

    pub(super) fn advance(&mut self, written: usize) {
        self.written += written;
        self.progress_at = Some(Instant::now());
        if self.written == self.line.len() {
            self.line = Vec::new();
            self.written = 0;
            self.replying_stop = false;
            if !self.owes_stop() {
                self.stop_since = None;
            }
        }
    }

    /// Only while a Stop's reply is owed: when the peer has read nothing for
    /// `limit`, counted from the later of its last progress and the moment that
    /// reply became owed.
    pub(super) fn stall_deadline(&self, limit: Duration) -> Option<Instant> {
        if !self.is_writing() || !self.owes_stop() {
            return None;
        }
        self.progress_at
            .max(self.stop_since)
            .map(|since| since + limit)
    }
}

pub(super) fn encode_line<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, ()> {
    match serde_json::to_vec(value) {
        Ok(mut line) => {
            line.push(b'\n');
            Ok(line)
        }
        Err(e) => {
            error!(error = %e, "failed to serialize an outgoing message; closing connection");
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A closing connection gets 5 s from its first close; a later close does not
    /// extend it.
    #[tokio::test(start_paused = true)]
    async fn a_close_gives_the_connection_five_seconds_from_the_first_close() {
        let mut outbox = Outbox::default();
        let first = Instant::now();
        outbox.close();
        assert_eq!(
            outbox.close_deadline(),
            Some(first + Duration::from_secs(5)),
            "a close gives the connection 5 s to send what it owes"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        outbox.close();
        assert_eq!(
            outbox.close_deadline(),
            Some(first + Duration::from_secs(5)),
            "a second close keeps the first deadline"
        );
    }
}
