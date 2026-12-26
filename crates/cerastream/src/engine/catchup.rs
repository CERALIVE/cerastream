//! The bounded RAM catch-up ring (ADR-0009 §6) — the CONTINUOUSLY-RETAINED
//! shadow window that lets a reconnect resume the stream instead of starting a
//! hole.
//!
//! It is ONE FIFO holding both chunks already handed to `transport.send` and
//! chunks not yet sent (§6.2); the boundary between them is a single sequence
//! cursor, never a second container. That is what makes ordering trivially
//! correct and the memory bound a single number (§7.1).
//!
//! Two roles move media through the ring:
//!   * the appsink producer — [`CatchUpRing::push`], non-blocking, bounded,
//!     drop-oldest, cannot fail (§7.3);
//!   * the ONE exclusive egress worker — [`CatchUpRing::next_unsent`] /
//!     [`CatchUpRing::commit_sent`] / [`CatchUpRing::rewind`] /
//!     [`CatchUpRing::skip_to_live`] (§7.2).
//!
//! The control path preallocates the free list at session start and grows it
//! when a live edit raises the ceiling (§6.1). Neither resets the cursors. A
//! passthrough camera ignores that ceiling: see [`CatchUpRing::follow_camera`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use cerastream_transport::PAYLOAD_FULL;

const NO_PRODUCTION: u64 = u64::MAX;

/// ADR-0009 §6.1 ABSOLUTE CAP on the window, whatever the formula yields. It is a
/// safety net, not an operating limit: it binds only above ≈53.7 Mbps, far
/// outside CeraLive's 4–12 Mbps range.
pub(crate) const RING_ABSOLUTE_CAP_BYTES: u64 = 64 * 1024 * 1024;
/// Lower clamp of `window_secs = clamp(configured SRT latency, 2 s ..= 8 s)`.
pub(crate) const RING_MIN_WINDOW_MS: u64 = 2_000;
/// Upper clamp of the same expression.
pub(crate) const RING_MAX_WINDOW_MS: u64 = 8_000;

/// The 25 % bitrate-overshoot headroom of `window_bytes = window_secs ×
/// max_configured_bitrate × 1.25`, kept as an exact rational so the budget is
/// integer arithmetic with no float rounding: `bps ÷ 8 × 5/4 == bps × 5 ÷ 32`,
/// and with `window` in ms that is `× 5 ÷ 32_000`.
const HEADROOM_NUM: u64 = 5;
const HEADROOM_DEN_MS: u64 = 32_000;

/// `window_secs = clamp(configured SRT latency, 2 s ..= 8 s)`, in ms.
#[must_use]
pub(crate) fn window_ms(srt_latency_ms: u32) -> u64 {
    u64::from(srt_latency_ms).clamp(RING_MIN_WINDOW_MS, RING_MAX_WINDOW_MS)
}

/// `window_bytes = window_secs × max_configured_bitrate × 1.25`, capped at
/// [`RING_ABSOLUTE_CAP_BYTES`] and floored at one full SRT payload so a
/// degenerate config still holds a chunk.
#[must_use]
pub(crate) fn window_bytes(srt_latency_ms: u32, max_bitrate_bps: u64) -> u64 {
    let budget = window_ms(srt_latency_ms)
        .saturating_mul(max_bitrate_bps)
        .saturating_mul(HEADROOM_NUM)
        / HEADROOM_DEN_MS;
    budget.clamp(PAYLOAD_FULL as u64, RING_ABSOLUTE_CAP_BYTES)
}

/// One retained chunk: its monotonic sequence, when it was produced (for the
/// age-based window and skip-to-live), and its bytes.
struct Retained {
    seq: u64,
    produced_ms: u64,
    ceiling_bps: u64,
    bytes: Vec<u8>,
    /// A rewind may cross the missing prefix even after the first retry.
    prefix_removed: bool,
}

/// What the egress worker was handed by [`CatchUpRing::next_unsent`].
pub(crate) struct Pending {
    /// The chunk's sequence, quoted back to [`CatchUpRing::commit_sent`].
    pub(crate) seq: u64,
    pub(crate) produced_ms: u64,
    /// Whether this chunk is the first after a discard/rewind and must carry the
    /// MPEG-TS `discontinuity_indicator`.
    pub(crate) discontinuous: bool,
}

/// A read-only snapshot of the ring, for telemetry and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RingStats {
    pub(crate) bytes: u64,
    pub(crate) retained_chunks: usize,
    /// Chunks produced but not yet successfully sent.
    pub(crate) backlog_chunks: usize,
    /// Chunks that left the ring WITHOUT having been sent — every one is a real
    /// media gap, and each contiguous run of them is marked exactly once.
    pub(crate) dropped_unsent: u64,
    pub(crate) high_water_bytes: u64,
    /// How many times the backlog aged past the window and was abandoned (§6.5).
    pub(crate) skip_to_live: u64,
}

struct RingInner {
    capacity_bytes: u64,
    max_bitrate_bps: u64,
    /// Set for passthrough, see [`CatchUpRing::follow_camera`].
    camera_paced: bool,
    chunks: VecDeque<Retained>,
    free: Vec<Vec<u8>>,
    free_cap: usize,
    bytes: u64,
    /// Sequence of `chunks.front()`; equals `next_seq` when empty.
    head_seq: u64,
    /// Sequence the next pushed chunk will carry.
    next_seq: u64,
    /// Sequence of the first chunk NOT yet successfully sent. `head_seq <=
    /// sent_seq <= next_seq` is the ring's whole invariant.
    sent_seq: u64,
    /// The lowest sequence a rewind may return to. It rises past anything this
    /// ring did NOT hand to the socket itself — chunks the disk spool absorbed, or
    /// a backlog skip-to-live abandoned. Replaying those would duplicate content
    /// the deeper tier already replayed, and announce a second discontinuity for
    /// one outage.
    resume_floor_seq: u64,
    /// Everything before this has been sent once, so a rewind repeats it.
    replay_end_seq: u64,
    /// Everything before this was held while there was no connection to send it on.
    outage_end_seq: u64,
    /// Media of the current outage aged out and is counted as a skip.
    outage_counted: bool,
    /// Set by any discard or rewind; cleared when the chunk that carried the mark
    /// is committed — so one gap is marked exactly once however many chunks it
    /// swallowed.
    discontinuity_pending: bool,
    closed: bool,
    dropped_unsent: u64,
    high_water: u64,
    skip_to_live: u64,
}

impl RingInner {
    fn take_buf(&mut self, len: usize) -> Vec<u8> {
        match self.free.pop() {
            Some(mut buf) => {
                buf.clear();
                buf.reserve(len);
                buf
            }
            None => Vec::with_capacity(len),
        }
    }

    fn recycle(&mut self, mut buf: Vec<u8>) {
        if self.free.len() < self.free_cap {
            buf.clear();
            self.free.push(buf);
        }
    }

    /// Drop the oldest retained chunk. Dropping one that was ALREADY sent just
    /// shrinks the replay depth; dropping an UNSENT one is a real media gap, so
    /// the sent cursor jumps over it and the next hand-out is marked.
    fn evict_front(&mut self) -> bool {
        let Some(chunk) = self.chunks.pop_front() else {
            return false;
        };
        self.bytes = self.bytes.saturating_sub(chunk.bytes.len() as u64);
        self.head_seq += 1;
        if self.head_seq > self.sent_seq {
            self.sent_seq = self.head_seq;
            self.dropped_unsent += 1;
            self.discontinuity_pending = true;
        }
        self.recycle(chunk.bytes);
        true
    }

    fn front_is_stale(&self, now_ms: u64, window_ms: u64) -> bool {
        match self.chunks.front() {
            // Only an ALREADY-SENT chunk ages out here; abandoning an unsent
            // backlog is skip_to_live's decision, never a side effect of a push.
            Some(front) => {
                front.seq < self.sent_seq && now_ms.saturating_sub(front.produced_ms) > window_ms
            }
            None => false,
        }
    }

    fn has_fresh_media(&self, now_ms: u64, window_ms: u64) -> bool {
        self.chunks
            .back()
            .is_some_and(|newest| now_ms.saturating_sub(newest.produced_ms) <= window_ms)
    }

    fn backlog_is_stale(&self, now_ms: u64, window_ms: u64) -> bool {
        self.chunks
            .get((self.sent_seq - self.head_seq) as usize)
            .is_some_and(|oldest| now_ms.saturating_sub(oldest.produced_ms) > window_ms)
    }
}

/// The bounded RAM catch-up ring (see the module note).
pub(crate) struct CatchUpRing {
    window_ms: u64,
    last_produced_ms: AtomicU64,
    inner: Mutex<RingInner>,
    ready: Condvar,
}

impl CatchUpRing {
    /// Build a ring of `capacity_bytes` retaining `window_ms` of media, with its
    /// initial chunk-buffer free list allocated up front (§6.1).
    pub(crate) fn new(window_ms: u64, capacity_bytes: u64) -> Self {
        let slots = (capacity_bytes / PAYLOAD_FULL as u64).max(1) as usize;
        let mut free = Vec::with_capacity(slots);
        for _ in 0..slots {
            free.push(Vec::with_capacity(PAYLOAD_FULL));
        }
        Self {
            window_ms,
            last_produced_ms: AtomicU64::new(NO_PRODUCTION),
            inner: Mutex::new(RingInner {
                capacity_bytes,
                max_bitrate_bps: 0,
                camera_paced: false,
                chunks: VecDeque::with_capacity(slots),
                free,
                free_cap: slots,
                bytes: 0,
                head_seq: 0,
                next_seq: 0,
                sent_seq: 0,
                resume_floor_seq: 0,
                replay_end_seq: 0,
                outage_end_seq: 0,
                outage_counted: false,
                discontinuity_pending: false,
                closed: false,
                dropped_unsent: 0,
                high_water: 0,
                skip_to_live: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// The ring sized for one session from its SRT latency and configured
    /// ceiling bitrate (ADR-0009 §6.1).
    pub(crate) fn for_session(srt_latency_ms: u32, max_bitrate_bps: u64) -> Self {
        let mut ring = Self::new(
            window_ms(srt_latency_ms),
            window_bytes(srt_latency_ms, max_bitrate_bps),
        );
        ring.inner.get_mut().max_bitrate_bps = max_bitrate_bps;
        ring
    }

    /// Passthrough: the camera sets the rate and ignores the configured ceiling.
    /// Bound the ring by its window instead, whatever the camera sends in it, up
    /// to the absolute cap. Buffers beyond the initial free list are allocated as
    /// media fills them, so memory follows the camera.
    pub(crate) fn follow_camera(&self) {
        let mut inner = self.inner.lock();
        inner.camera_paced = true;
        inner.capacity_bytes = RING_ABSOLUTE_CAP_BYTES;
    }

    /// Live edits are serialized by the session lock. Keep the largest budget
    /// until stop so a reduction cannot evict queued media.
    pub(crate) fn set_max_bitrate(&self, max_bitrate_bps: u64) {
        let capacity = window_bytes(self.window_ms as u32, max_bitrate_bps);
        let slots = (capacity / PAYLOAD_FULL as u64) as usize;
        let old_slots = {
            let mut inner = self.inner.lock();
            if capacity <= inner.capacity_bytes {
                inner.max_bitrate_bps = max_bitrate_bps;
                return;
            }
            inner.free_cap
        };
        // Allocate payload buffers without holding up either media thread.
        let extra: Vec<_> = (old_slots..slots)
            .map(|_| Vec::with_capacity(PAYLOAD_FULL))
            .collect();
        let mut inner = self.inner.lock();
        let chunks = inner.chunks.len();
        let free = inner.free.len();
        inner.chunks.reserve_exact(slots.saturating_sub(chunks));
        inner.free.reserve_exact(slots.saturating_sub(free));
        inner.free.extend(extra);
        inner.free_cap = slots;
        inner.capacity_bytes = capacity;
        inner.max_bitrate_bps = max_bitrate_bps;
    }

    /// Only scan on socket replacement. A lower ceiling cannot shorten the
    /// margin for media already handed to the old socket at a higher rate. A
    /// camera has no ceiling to go by, only the rate it really sent.
    pub(crate) fn rewind_bitrate_bps(&self) -> u64 {
        let inner = self.inner.lock();
        let mut replayable = inner
            .chunks
            .iter()
            .take_while(|chunk| chunk.seq < inner.sent_seq)
            .filter(|chunk| chunk.seq >= inner.resume_floor_seq)
            .peekable();
        if inner.camera_paced {
            let start_ms = replayable.peek().map_or(0, |chunk| chunk.produced_ms);
            let (bytes, end_ms) = replayable.fold((0, start_ms), |(bytes, _), chunk| {
                (bytes + chunk.bytes.len() as u64, chunk.produced_ms)
            });
            return bytes * 8_000 / end_ms.saturating_sub(start_ms).max(1);
        }
        replayable.fold(inner.max_bitrate_bps, |rate, chunk| {
            rate.max(chunk.ceiling_bps)
        })
    }

    pub(crate) fn capacity_bytes(&self) -> u64 {
        self.inner.lock().capacity_bytes
    }

    /// Producer evidence survives draining or discarding the backlog.
    pub(crate) fn last_produced_ms(&self) -> Option<u64> {
        let last = self.last_produced_ms.load(Ordering::Relaxed);
        (last != NO_PRODUCTION).then_some(last)
    }

    /// Producer side (the appsink streaming thread): retain one chunk. Never
    /// blocks, never fails; at capacity it drops the oldest and continues.
    pub(crate) fn push(&self, chunk: &[u8], now_ms: u64) {
        let need = chunk.len() as u64;
        let mut inner = self.inner.lock();
        if inner.closed {
            return;
        }
        self.last_produced_ms.store(now_ms, Ordering::Relaxed);
        while inner.front_is_stale(now_ms, self.window_ms) {
            inner.evict_front();
        }
        // A single chunk larger than the whole window is dropped rather than
        // wiping the ring for one record (the disk spool makes the same call).
        if need > inner.capacity_bytes {
            inner.dropped_unsent += 1;
            inner.discontinuity_pending = true;
            return;
        }
        while inner.bytes + need > inner.capacity_bytes && inner.evict_front() {}
        let mut buf = inner.take_buf(chunk.len());
        buf.extend_from_slice(chunk);
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.bytes += need;
        if inner.bytes > inner.high_water {
            inner.high_water = inner.bytes;
        }
        let ceiling_bps = inner.max_bitrate_bps;
        inner.chunks.push_back(Retained {
            seq,
            ceiling_bps,
            produced_ms: now_ms,
            bytes: buf,
            prefix_removed: false,
        });
        drop(inner);
        self.ready.notify_one();
    }

    /// Worker side: copy the next unsent chunk into `out` and describe it, or
    /// `None` when the ring closed or `timeout` elapsed with nothing to send.
    /// Event-driven — there is no per-iteration chunk budget anywhere (§6.3).
    pub(crate) fn next_unsent(&self, out: &mut Vec<u8>, timeout: Duration) -> Option<Pending> {
        let mut inner = self.inner.lock();
        loop {
            if inner.closed {
                return None;
            }
            if inner.sent_seq < inner.next_seq {
                let index = (inner.sent_seq - inner.head_seq) as usize;
                let chunk = &inner.chunks[index];
                out.clear();
                out.extend_from_slice(&chunk.bytes);
                return Some(Pending {
                    seq: chunk.seq,
                    produced_ms: chunk.produced_ms,
                    discontinuous: inner.discontinuity_pending || chunk.prefix_removed,
                });
            }
            if self.ready.wait_for(&mut inner, timeout).timed_out() {
                return None;
            }
        }
    }

    /// Worker side: `seq` was DELIVERED to the transport. A no-op when a
    /// concurrent overflow already moved the cursor past it.
    pub(crate) fn commit_sent(&self, seq: u64) {
        let mut inner = self.inner.lock();
        if inner.sent_seq == seq {
            inner.sent_seq += 1;
            inner.outage_counted = false;
            inner.discontinuity_pending = false;
        }
    }

    /// Trim only this record, not the rewind window. Earlier records may
    /// still be queued on the socket that is about to be replaced.
    pub(crate) fn commit_prefix(&self, seq: u64, accepted: usize) {
        let mut inner = self.inner.lock();
        if inner.sent_seq == seq {
            let index = (seq - inner.head_seq) as usize;
            inner.chunks[index].bytes.drain(..accepted);
            inner.chunks[index].prefix_removed = true;
            inner.bytes -= accepted as u64;
        }
    }

    /// Worker side: `seq` left the ring's responsibility WITHOUT being delivered —
    /// the disk spool behind the ring took it. The resume floor rises with the
    /// cursor, so a later reconnect never rewinds across the handover and
    /// re-sends what that tier is itself about to replay.
    pub(crate) fn commit_absorbed(&self, seq: u64) {
        let mut inner = self.inner.lock();
        if inner.sent_seq == seq {
            inner.sent_seq += 1;
            inner.discontinuity_pending = false;
        }
        inner.resume_floor_seq = inner.sent_seq;
    }

    /// Worker side: move the sent cursor back over `chunks` retained chunks so a
    /// reconnect replays from the `SRTO_SNDDATA` resume point (§6.4). Bounded by
    /// what the window still holds; the first replayed chunk is marked.
    pub(crate) fn rewind(&self, chunks: usize) {
        let mut inner = self.inner.lock();
        inner.outage_end_seq = inner.next_seq;
        let target = inner
            .sent_seq
            .saturating_sub(chunks as u64)
            .max(inner.head_seq)
            .max(inner.resume_floor_seq);
        if target < inner.sent_seq {
            inner.replay_end_seq = inner.replay_end_seq.max(inner.sent_seq);
            inner.sent_seq = target;
            inner.discontinuity_pending = true;
            drop(inner);
            self.ready.notify_one();
        }
    }

    /// The span of the last `chunks` that were sent, in media time.
    pub(crate) fn sent_span_ms(&self, chunks: usize) -> u64 {
        let inner = self.inner.lock();
        let end = (inner.sent_seq - inner.head_seq) as usize;
        let mut sent = inner.chunks.range(end.saturating_sub(chunks)..end);
        let first = sent.next();
        let last = sent.next_back().or(first);
        first.zip(last).map_or(0, |(first, last)| {
            last.produced_ms.saturating_sub(first.produced_ms)
        })
    }

    /// Worker side: nothing can be sent until the connection is replaced, so what
    /// piles up now is an outage and no congestion (§6.5).
    pub(crate) fn mark_outage(&self) {
        let mut inner = self.inner.lock();
        inner.outage_end_seq = inner.next_seq;
    }

    /// [`Self::skip_to_live`]'s test WITHOUT its discard, so the worker can hand
    /// an aged backlog to a deeper tier instead of losing it. Asking
    /// `skip_to_live` is not an option: asking it is what destroys the backlog.
    pub(crate) fn backlog_aged(&self, now_ms: u64) -> bool {
        self.inner.lock().backlog_is_stale(now_ms, self.window_ms)
    }

    /// Worker side, evaluated every iteration (§6.5): if the oldest UNSENT chunk
    /// is older than the window, abandon the whole backlog, mark the next live
    /// chunk discontinuous, and resume live. Media held during an outage is no such
    /// backlog while any of it is fresh. ONE atomic operation on the deque —
    /// there is no intermediate state in which it is half-cleared or the flag is
    /// set without the clear having happened.
    pub(crate) fn skip_to_live(&self, now_ms: u64) -> bool {
        let mut inner = self.inner.lock();
        // Repeated media is no backlog and an outage is no congestion: pass over
        // what is too old, or it takes what is still fresh down with it.
        let end = if inner.has_fresh_media(now_ms, self.window_ms) {
            inner.outage_end_seq
        } else {
            inner.replay_end_seq
        };
        let dropped = inner.dropped_unsent;
        while inner.sent_seq < end && inner.backlog_is_stale(now_ms, self.window_ms) {
            inner.dropped_unsent += u64::from(inner.sent_seq >= inner.replay_end_seq);
            inner.sent_seq += 1;
            inner.discontinuity_pending = true;
        }
        // An outage is one skip, however long media keeps ageing out of it.
        if inner.dropped_unsent > dropped && !inner.outage_counted {
            inner.outage_counted = true;
            inner.skip_to_live += 1;
            return true;
        }
        if !inner.backlog_is_stale(now_ms, self.window_ms) {
            return false;
        }
        let abandoned = inner.next_seq - inner.sent_seq;
        while let Some(chunk) = inner.chunks.pop_front() {
            inner.bytes = inner.bytes.saturating_sub(chunk.bytes.len() as u64);
            inner.recycle(chunk.bytes);
        }
        inner.head_seq = inner.next_seq;
        inner.sent_seq = inner.next_seq;
        inner.resume_floor_seq = inner.next_seq;
        inner.dropped_unsent += abandoned;
        inner.skip_to_live += 1;
        inner.discontinuity_pending = true;
        true
    }

    /// Wake every waiter and refuse further pushes — shutdown's first move, so
    /// the worker leaves `next_unsent` at once and the join stays bounded (§7.5).
    pub(crate) fn close(&self) {
        self.inner.lock().closed = true;
        self.ready.notify_all();
    }

    pub(crate) fn stats(&self) -> RingStats {
        let inner = self.inner.lock();
        RingStats {
            bytes: inner.bytes,
            retained_chunks: inner.chunks.len(),
            backlog_chunks: (inner.next_seq - inner.sent_seq) as usize,
            dropped_unsent: inner.dropped_unsent,
            high_water_bytes: inner.high_water,
            skip_to_live: inner.skip_to_live,
        }
    }
}
