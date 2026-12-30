//! The ONE exclusive egress worker (ADR-0009 §7). The signals that arm it — the
//! `SRTO_SNDDATA` detector, the resume point, the edge log — live beside it in
//! [`super::egress_signals`].
//!
//! Concurrency ownership, non-negotiable and load-bearing rather than tidy:
//!
//! * this thread owns ALL of `transport.send` / `start` / `stop`; reconnect,
//!   disk-spool replay and live egress all execute here and nowhere else;
//! * the supervision loop performs NO egress work — a single unpaced `srt_send`
//!   was measured blocking ~2.0 s, and that thread pets `WatchdogSec` and
//!   observes SIGTERM;
//! * ONLY a successful `transport.send` records egress liveness. Retained bytes
//!   and dropped bytes NEVER do, which is what makes the watchdog backstop mean
//!   something again (§9.1);
//! * shutdown joins egress on the retained native worker, not on the control plane.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::thread;
#[cfg(test)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use cerastream_core::liveness::FrameLiveness;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StartParams;
use cerastream_ipc::EventBus;
use cerastream_transport::reconnect::ReconnectOutcome;
use cerastream_transport::{Transport, TransportError};

use crate::spool::DiskSpool;

use super::buffering::drain_step;
use super::catchup::CatchUpRing;
use super::egress_signals::{
    resume_rewind_chunks, LinkEdgeLog, SendBufferDetector, RECONNECT_POLL_MS, STATS_POLL_MS,
};
use super::encode::streaming_status;
use super::pipeline::{egress_chunk_guarded, EgressOutcome};
use super::transport::EgressReconnectOutcome;
use super::{mark_chunk_discontinuous, Engine, Inner};

mod picture_tail;
use picture_tail::PictureTail;

/// Upper bound on the shutdown join of the egress worker. It must clear ONE
/// blocking `srt_send` — measured at ~2.0 s on a saturated socket (ADR-0009
/// §3.3) — and still leave room inside the 5 000 ms config-change teardown
/// deadline. An overrun detaches the thread rather than waiting: `TimeoutStopSec`
/// does not forgive.
#[cfg(test)]
pub(crate) const EGRESS_JOIN_DEADLINE_MS: u64 = 2_500;

/// How long the worker parks when there is nothing to send, no reconnect to
/// advance, or the episode is waiting out its backoff.
const WORKER_IDLE_MS: u64 = 20;

/// How long ONE disk-spool replay pass runs before the worker hands the ring's
/// accumulated tail over to it. NOT a chunk budget — nothing inside a slice caps
/// throughput — purely the interleave granularity (see [`drain_spool`]).
const DRAIN_SLICE_MS: u64 = 50;

/// The slice of engine state the egress worker (and the supervision-side
/// `reconnect_tick`/`drain_tick` shims) reach the live session through. It is
/// deliberately NOT an `Engine` handle: the worker owns transport lifecycle, not
/// engine lifecycle.
#[derive(Clone)]
pub(crate) struct EgressCtx {
    pub(super) trace: Option<super::launch_watch::diagnostics::Trace>,
    pub(crate) inner: Arc<Mutex<Inner>>,
    pub(crate) bus: Option<EventBus>,
    pub(crate) origin: Instant,
    #[cfg(test)]
    pub(crate) clock: Option<Arc<std::sync::atomic::AtomicU64>>,
}

#[derive(PartialEq)]
pub(super) enum Interrupted {
    BeforePart(usize),
    Full,
}

impl EgressCtx {
    pub(crate) fn now_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock.load(Ordering::Relaxed);
        }
        self.origin.elapsed().as_millis() as u64
    }

    /// Distinguish a clean cut between parts from a stopped full-buffer retry.
    /// A marker never contributes to liveness or a retained byte offset.
    pub(super) fn send_media(
        &self,
        transport: &dyn Transport,
        delivery: (&FrameLiveness, &Mutex<super::mux_continuity::Accepted>),
        payload: &[u8],
        payload_size: usize,
        open: impl Fn() -> bool,
        marker: Option<&super::types::Marker>,
    ) -> Result<usize, Interrupted> {
        // A full send buffer is not a dead link. Offering the bytes again lets libsrt
        // drop late packets to make room, and lets Stop end the wait.
        let offer = |bytes: &[u8], prefix| {
            if !open() {
                return Err(Interrupted::BeforePart(prefix));
            }
            loop {
                match transport.send(bytes) {
                    Err(TransportError::SendBufferFull) if open() => {}
                    Err(TransportError::SendBufferFull) => return Err(Interrupted::Full),
                    result => break Ok(result.unwrap_or(0)),
                }
            }
        };
        if let Some(marker) = marker {
            if offer(marker, 0)? != marker.len() {
                return Ok(0);
            }
        }
        let mut sent = 0;
        for part in payload.chunks(payload_size.clamp(1, cerastream_transport::PAYLOAD_FULL)) {
            let accepted = offer(part, sent)?;
            if accepted > 0 {
                let (liveness, counters) = delivery;
                counters.lock().record(&payload[sent..], accepted);
                liveness.record(self.now_ms());
                self.trace_first_send(liveness);
                sent += accepted;
            }
            if accepted != part.len() {
                break;
            }
        }
        Ok(sent)
    }

    pub(super) fn trace_first_send(&self, liveness: &FrameLiveness) {
        if let Some(t) = &self.trace {
            if liveness.count() == 1 {
                cerastream_core::jlog!(Info, "change.delivery {t} stage=first_send worker_started=true sends=1 result=accepted");
            }
        }
    }

    pub(crate) fn publish(&self, event: Event) {
        if let Some(bus) = &self.bus {
            bus.publish(event);
        }
    }

    /// The resumed-streaming `Status` for the live session, or `None` if it went
    /// away underneath us.
    fn publish_resumed_status(&self, ring: &Arc<CatchUpRing>) {
        let inner = self.inner.lock();
        let Some(session) = inner.session.as_ref() else {
            return;
        };
        if !Arc::ptr_eq(ring, &session.egress.ring)
            || inner.quarantined()
            || (inner.attempt_owner.is_some()
                && inner.state != cerastream_ipc::messages::StreamState::Streaming)
        {
            return;
        }
        self.publish(
            streaming_status(
                None,
                session.active_profile.clone(),
                session.active_encode(),
                session.preview_encoder_realized(),
                session.audio_report(),
            )
            .with_attempt(inner.attempt_id()),
        );
    }
}

/// The per-session egress flags the worker, the bus-error classifier and the
/// bounded shutdown all share. Grouped because they are created, cloned and torn
/// down as one unit, and because five parallel `Arc<AtomicBool>` fields on
/// `Session` invite exactly one of them being forgotten at a construction site.
#[derive(Clone)]
pub(crate) struct EgressHandles {
    pub(super) timeline: super::mux_timeline::Timeline,
    pub(super) accepted: Arc<Mutex<super::mux_continuity::Accepted>>,
    #[cfg(test)]
    pub(crate) ring_drain_checkpoint: RingDrainCheckpoint,
    #[cfg(test)]
    pub(super) before_keyframe_claim: RingDrainCheckpoint,
    /// Closes only the reconnect lane; a healthy worker can still flush media.
    pub(crate) reconnect_cancel: Arc<cerastream_transport::ReconnectCancel>,
    /// The bounded RAM catch-up ring (ADR-0009 §6): the ONE buffer, holding both
    /// already-sent chunks retained for replay and chunks not yet sent, in one
    /// FIFO. The appsink pushes; the egress worker consumes.
    pub(crate) ring: Arc<CatchUpRing>,
    /// Set when reconnect terminates (§9.1); the worker stops sending and the
    /// supervisor withholds watchdog pings.
    pub(crate) terminal: Arc<AtomicBool>,
    /// Whether egress is currently known-down. Read by the bus-error classifier so
    /// an egress-induced pipeline error is not misdiagnosed as a capture fault
    /// (§9.4), and by the buffering telemetry.
    pub(crate) down: Arc<AtomicBool>,
    pub(super) recovery_keyframe: Arc<AtomicBool>,
    /// Stop must allow the tail to drain while the original socket is in doubt
    /// or the worker has yet to apply a reconnect result.
    pub(crate) reconnect_in_flight: Arc<AtomicBool>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) sends_closed: Arc<AtomicBool>,
    pub(super) operator_stop: Arc<Mutex<Option<Instant>>>,
    /// Flipped by the worker as its LAST act, so shutdown can join it under a
    /// deadline instead of parking on a blocking `srt_send` (§7.5).
    pub(crate) finished: Arc<AtomicBool>,
    /// Last `SRTO_SNDDATA` depth the worker observed — the resume point a replay
    /// rewinds to after a reconnect (§6.4).
    pub(crate) snd_buf_pkts: Arc<AtomicI32>,
}

#[cfg(test)]
type RingDrainCheckpoint = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

impl EgressHandles {
    /// Sized for one `start` request (ADR-0009 §6.1).
    pub(crate) fn for_start(params: &StartParams) -> Self {
        Self::for_session(
            params.srt.latency_ms,
            u64::from(params.bitrate.max_bitrate) * 1_000,
        )
    }

    /// Sized for one session from its SRT latency and configured ceiling bitrate.
    pub(crate) fn for_session(srt_latency_ms: u32, max_bitrate_bps: u64) -> Self {
        Self {
            timeline: Default::default(),
            accepted: Arc::default(),
            #[cfg(test)]
            ring_drain_checkpoint: Arc::default(),
            #[cfg(test)]
            before_keyframe_claim: Arc::default(),
            reconnect_cancel: Arc::default(),
            ring: Arc::new(CatchUpRing::for_session(srt_latency_ms, max_bitrate_bps)),
            terminal: Arc::new(AtomicBool::new(false)),
            down: Arc::new(AtomicBool::new(false)),
            recovery_keyframe: Arc::default(),
            reconnect_in_flight: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            sends_closed: Arc::new(AtomicBool::new(false)),
            operator_stop: Arc::default(),
            finished: Arc::new(AtomicBool::new(false)),
            snd_buf_pkts: Arc::new(AtomicI32::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn reach_ring_drain_checkpoint(&self) {
        let checkpoint = self.ring_drain_checkpoint.lock().take();
        if let Some(checkpoint) = checkpoint {
            checkpoint();
        }
    }
}

impl Engine {
    /// The slice of engine state the egress worker and the `reconnect_tick` /
    /// `drain_tick` shims reach the live session through.
    pub(crate) fn egress_ctx(&self) -> EgressCtx {
        EgressCtx {
            trace: None,
            inner: Arc::clone(&self.inner),
            bus: self.bus.get().cloned(),
            origin: self.origin,
            #[cfg(test)]
            clock: None,
        }
    }
}

/// Everything the worker owns for the life of one session.
pub(crate) struct EgressWorker {
    pub(super) recovery_enabled: bool,
    pub(crate) transport: Arc<dyn Transport>,
    pub(crate) spool: Option<Arc<DiskSpool>>,
    pub(crate) liveness: Arc<FrameLiveness>,
    pub(crate) reconnect_request: Arc<AtomicBool>,
    pub(crate) handles: EgressHandles,
    pub(crate) latency_ms: u32,
    pub(crate) payload_size: usize,
    pub(crate) ctx: EgressCtx,
}

pub(super) enum Resume {
    Original,
    Replacement,
}

impl EgressWorker {
    pub(super) fn rewind_after_replacement(&self) {
        *self.handles.accepted.lock() = Default::default();
        let rewind = resume_rewind_chunks(
            self.handles.snd_buf_pkts.load(Ordering::Relaxed),
            self.latency_ms,
            self.handles.ring.rewind_bitrate_bps(),
            self.payload_size,
        );
        self.handles.ring.rewind(rewind);
    }

    #[cfg(test)]
    pub(super) fn send_ring_chunk(&self, payload: &[u8]) -> EgressOutcome {
        self.send_pending(payload, None, &mut PictureTail::default())
    }

    fn send_pending(
        &self,
        payload: &[u8],
        marker: Option<&super::types::Marker>,
        tail: &mut PictureTail,
    ) -> EgressOutcome {
        let open = || !self.handles.sends_closed.load(Ordering::Acquire);
        egress_chunk_guarded(
            payload,
            marker.is_some(),
            self.spool.as_deref(),
            &self.reconnect_request,
            open,
            || {
                let sent = self.ctx.send_media(
                    self.transport.as_ref(),
                    (&self.liveness, &self.handles.accepted),
                    payload,
                    self.payload_size,
                    || {
                        open()
                            && (self.spool.is_some() || !self.handles.stop.load(Ordering::Acquire))
                    },
                    marker,
                );
                tail.record(payload, &sent);
                if sent != Ok(payload.len()) {
                    self.handles
                        .recovery_keyframe
                        .store(false, Ordering::Release);
                }
                sent.ok()
            },
        )
    }

    fn set_reconnect_in_flight(&self, pending: bool) {
        self.handles
            .reconnect_in_flight
            .store(pending, Ordering::Release);
    }

    pub(super) fn on_ring_sent(&self, resume_pending: &mut Option<Resume>) {
        self.handles.down.store(false, Ordering::Release);
        if let Some(resume) = resume_pending.take() {
            // Replacement always loses media, so it needs no peer-silence threshold.
            if self.recovery_enabled && matches!(resume, Resume::Replacement) {
                self.handles
                    .recovery_keyframe
                    .store(true, Ordering::Release);
            }
            self.ctx.publish_resumed_status(&self.handles.ring);
        }
    }
}

/// The worker body. Event-driven throughout: there is deliberately NO per-tick
/// chunk budget anywhere on this path — the 13.47 Mbps replay ceiling the old
/// tick-bound drain imposed is removed by construction, not retuned (§6.3).
pub(crate) fn egress_loop(worker: EgressWorker) {
    let mut buf: Vec<u8> = Vec::with_capacity(worker.payload_size.max(1) * 8);
    let mut tail = PictureTail::default();
    // A replacement can rewind previously accepted groups. Those are
    // replay, not a fresh picture eligible for operator completion.
    let mut sent_through = None;
    let mut detector = SendBufferDetector::default();
    let mut last_answer = None;
    let recovery_keyframe = &worker.handles.recovery_keyframe;
    // Short gaps usually fit retransmission; reserve half the session latency for catching up.
    let min_silence_ms = u64::from(worker.latency_ms).div_ceil(2);
    let mut log = LinkEdgeLog::default();
    let mut last_stats = Instant::now();
    let mut last_reconnect_poll = Instant::now();
    let mut resume_pending = None;
    // An episode stays open across many iterations: `reconnect_request` is a
    // one-shot edge that `reconnect_step` consumes, so the worker — not the flag —
    // is what remembers the episode still needs pumping.
    let mut reconnecting = false;
    let mut alarm_depth = None;
    // Distinct from `down`: `down` is the reported FACT that nothing is reaching
    // the receiver; `blocked` is the decision to stop offering the socket bytes.
    // With a disk spool behind the ring the egress is down yet the worker must
    // keep draining the ring INTO that spool — stopping there would let the ring
    // age out and skip-to-live would discard media the operator asked us to keep.
    // So a failure only blocks the worker when nothing can absorb the chunk.
    let blocks_on_failure = worker.spool.is_none();
    let mut blocked = false;
    // After an uplink cut the peer may have nothing to acknowledge until we send.
    let mut in_doubt = false;
    let idle = Duration::from_millis(WORKER_IDLE_MS);
    let reconnect_poll = Duration::from_millis(RECONNECT_POLL_MS);

    while !worker.handles.stop.load(Ordering::Acquire)
        && !worker.handles.sends_closed.load(Ordering::Acquire)
    {
        let now_ms = worker.ctx.now_ms();

        // A disk spool engaged behind the ring changes what the ring IS: a hand-off
        // queue to a deeper tier, not the last line. Keep it emptied into that
        // tier's tail — including right before a connect attempt, which blocks for
        // seconds against a dead endpoint — and do NOT age it out underneath the
        // operator who explicitly chose completeness over liveness.
        //
        // Engaging it on a send FAILURE (`egress_chunk`) is not enough, and the
        // gap is not theoretical: the §3.5 detector declares the egress down from
        // the send-buffer signal alone and BLOCKS the worker, so `egress_chunk`
        // never runs for the whole outage and the only engage site is unreachable.
        // Measured on an Orange Pi 5+ at 4500 kbps, the detector fired 0.361 s
        // after the cut and the spool then absorbed 0 bytes while §6.5 discarded
        // the backlog nine times. So the ring's own "the window ran out" is the
        // engage edge too: that is the moment the backlog must move DOWN a tier.
        //
        // Gated on the egress already being REPORTED DOWN, which is what makes
        // this an outage edge rather than a congestion one. A link that is merely
        // slow — peer answering, RTT fresh, `send()` still returning Ok — also
        // ages its backlog, and engaging there would be a silent disaster: the
        // spool absorbs, `egress_chunk` then diverts every later chunk to disk,
        // the `Absorbed` arm never sets `reconnect_request`, so no episode opens,
        // so `start_drain` never fires and nothing is ever replayed. §6.5's
        // discard is the CORRECT answer to congestion; the disk tier is for a
        // link that is actually down.
        //
        // And gated on `!terminal` for a narrower reason: the ORIGINAL engage
        // site sits below the terminal check, so once §9.1 has latched, nothing
        // could previously start absorbing. This edge must not create an
        // engagement the old one could not — a spent reconnect window can never
        // open the drain session that is the only thing which replays the spool,
        // so a first engagement here would write media nobody can ever read. An
        // already-engaged spool keeps absorbing below, exactly as before.
        let mut spool_absorbing = worker.spool.as_ref().is_some_and(|s| s.is_engaged());
        if !spool_absorbing
            && worker.handles.down.load(Ordering::Acquire)
            && !worker.handles.terminal.load(Ordering::Acquire)
        {
            if let Some(spool) = worker.spool.as_ref() {
                if worker.handles.ring.backlog_aged(now_ms) {
                    spool.set_engaged(true);
                    spool_absorbing = true;
                    cerastream_core::jlog!(
                        Info,
                        "egress backlog aged past the catch-up window; \
                         the disk spool behind the ring is absorbing it"
                    );
                }
            }
        }
        if let (true, Some(spool)) = (spool_absorbing, worker.spool.as_ref()) {
            if !absorb_into_spool_tail(&worker, spool, &mut buf) {
                break;
            }
        }

        // §6.5 — evaluated on EVERY iteration, never on a timer.
        if !spool_absorbing && worker.handles.ring.skip_to_live(now_ms) {
            cerastream_core::jlog!(
                Info,
                "egress backlog aged past the catch-up window; resuming at live"
            );
        }

        // §9.1 — terminal reconnect leaves recovery to the watchdog.
        if worker.handles.terminal.load(Ordering::Acquire) {
            thread::sleep(idle);
            continue;
        }

        if worker.reconnect_request.load(Ordering::Acquire) {
            recovery_keyframe.store(false, Ordering::Release);
            reconnecting = true;
        }
        if reconnecting
            && (blocked || last_reconnect_poll.elapsed() >= reconnect_poll)
            && worker.handles.reconnect_cancel.check().is_ok()
        {
            tail = PictureTail::default();
            last_reconnect_poll = Instant::now();
            worker.set_reconnect_in_flight(true);
            match worker.ctx.reconnect_step(
                &worker.handles.reconnect_cancel,
                &mut alarm_depth,
                || worker.ctx.now_ms(),
            ) {
                Some(EgressReconnectOutcome::Recovered) => {
                    // The original socket kept its queued data: only send the
                    // unsent tail, never rewind already-accepted media into it.
                    detector.rearm();
                    reconnecting = false;
                    blocked = false;
                    worker.handles.down.store(false, Ordering::Release);
                    resume_pending = Some(Resume::Original);
                    drain_spool(&worker, &mut buf);
                }
                Some(EgressReconnectOutcome::Finished(ReconnectOutcome::Reconnected {
                    ..
                })) => {
                    worker.rewind_after_replacement();
                    detector.rearm();
                    last_answer = None;
                    reconnecting = false;
                    blocked = false;
                    worker.handles.down.store(false, Ordering::Release);
                    log.note_up(now_ms);
                    resume_pending = Some(Resume::Replacement);
                    // A disk spool that engaged behind the ring holds the OLDER
                    // content: replay it first, unbounded, on this thread.
                    drain_spool(&worker, &mut buf);
                }
                // Exhausted / Permanent already latched `terminal` and published
                // the honest terminal event inside `reconnect_step`.
                Some(EgressReconnectOutcome::Finished(
                    ReconnectOutcome::Exhausted { .. } | ReconnectOutcome::Permanent { .. },
                )) => {
                    reconnecting = false;
                    blocked = false;
                }
                None => {}
            }
            worker.set_reconnect_in_flight(false);
            if worker.handles.sends_closed.load(Ordering::Acquire) {
                break;
            }
            if worker.handles.terminal.load(Ordering::Acquire) {
                continue;
            }
        }
        if blocked {
            thread::sleep(idle);
            continue;
        }

        if last_stats.elapsed() >= Duration::from_millis(STATS_POLL_MS) {
            last_stats = Instant::now();
            if let Ok(stats) = worker.transport.stats() {
                let depth = stats.send_buf_pkts.unwrap_or(0);
                worker.handles.snd_buf_pkts.store(depth, Ordering::Relaxed);
                if !detector.continuous_feedback(stats.peer_feedback_packets) {
                    last_answer = None;
                }
                if detector.observe_peer_feedback(stats.peer_feedback_packets) {
                    let answered_at = worker.ctx.now_ms();
                    let previous = last_answer.replace(answered_at);
                    if in_doubt {
                        in_doubt = false;
                        resume_pending = Some(Resume::Original);
                        worker.handles.down.store(false, Ordering::Release);
                        if worker.recovery_enabled
                            && previous
                                .is_some_and(|at| answered_at.saturating_sub(at) >= min_silence_ms)
                        {
                            recovery_keyframe.store(true, Ordering::Release);
                        }
                        worker.set_reconnect_in_flight(false);
                    }
                }
                if !reconnecting && !in_doubt && detector.observe(depth, stats.rtt_ms) {
                    recovery_keyframe.store(false, Ordering::Release);
                    log.note_down(
                        now_ms,
                        "send backlog elevated (SRTO_SNDDATA) with a stale RTT",
                    );
                    if worker.spool.is_none() {
                        in_doubt = true;
                        // Stop must still give this usable sender its tail.
                        worker.set_reconnect_in_flight(true);
                        worker.handles.down.store(true, Ordering::Release);
                        continue;
                    }
                    worker.handles.down.store(true, Ordering::Release);
                    // The detector is a SIGNAL, not a send failure, so nothing has
                    // set the session-level request `reconnect_step` needs in order
                    // to `begin()` an episode. Without this the early path detects
                    // the outage in 450 ms and then waits forever on an episode
                    // nobody opened — measured on the board as a 30 s outage that
                    // never recovered and died to the watchdog 73 s later.
                    if worker.handles.sends_closed.load(Ordering::Acquire) {
                        break;
                    }
                    worker.reconnect_request.store(true, Ordering::Release);
                    alarm_depth = Some(depth);
                    reconnecting = true;
                    blocked = true;
                    continue;
                }
            }
        }

        let Some(pending) = worker.handles.ring.next_unsent(&mut buf, idle) else {
            continue;
        };
        let marker = if pending.discontinuous {
            tail = PictureTail::default();
            mark_chunk_discontinuous(&mut buf)
        } else {
            None
        };
        let outcome = worker.send_pending(&buf, marker.as_ref(), &mut tail);
        if in_doubt
            || reconnecting
            || resume_pending.is_some()
            || sent_through.is_some_and(|seq| pending.seq <= seq)
        {
            tail = PictureTail::default();
        }
        match outcome {
            EgressOutcome::Sent => {
                sent_through = sent_through.max(Some(pending.seq));
                worker.handles.ring.commit_sent(pending.seq);
                if in_doubt {
                    continue; // Accepted by a socket whose peer may be gone.
                }
                log.note_up(now_ms);
                blocked = false;
                // §9.3 — a handshake alone never announces resumed delivery.
                worker.on_ring_sent(&mut resume_pending);
            }
            // Disk owns the unsent remainder. Any accepted prefix already
            // counted for liveness, but the link still needs recovery.
            EgressOutcome::Absorbed => {
                worker.handles.ring.commit_absorbed(pending.seq);
                log.note_down(
                    now_ms,
                    "transport send failed; the disk spool behind the ring is absorbing",
                );
                worker.handles.down.store(true, Ordering::Release);
                reconnecting = true;
            }
            failure @ (EgressOutcome::Failed | EgressOutcome::Partial(_)) => {
                if let EgressOutcome::Partial(accepted) = failure {
                    worker.handles.ring.commit_prefix(pending.seq, accepted);
                }
                if std::mem::take(&mut in_doubt) {
                    worker.set_reconnect_in_flight(false);
                }
                log.note_down(now_ms, "transport send failed");
                worker.handles.down.store(true, Ordering::Release);
                reconnecting = true;
                blocked = blocks_on_failure;
            }
            EgressOutcome::Stopped => break,
        }
    }
    tail.finish(&worker, &mut buf);
    worker.set_reconnect_in_flight(false);
    worker.handles.finished.store(true, Ordering::Release);
}

/// Replay the engaged disk spool on the worker thread, interleaved with moving
/// whatever the producer queued meanwhile onto that spool's TAIL. A no-op without
/// a spool — the shipped default, where the RAM ring is the whole story.
///
/// The interleave is what keeps store-and-forward's promise. Replaying to
/// completion first would leave everything encoded during the replay sitting
/// unsent in the RAM ring, ageing past `window_secs` — so skip-to-live would then
/// correctly, and uselessly, throw it away. An operator who opted into the disk
/// tier chose completeness over liveness; the tail hand-off is how they get it.
pub(super) fn drain_spool(worker: &EgressWorker, buf: &mut Vec<u8>) {
    let Some(spool) = worker.spool.as_ref() else {
        return;
    };
    let slice = Duration::from_millis(DRAIN_SLICE_MS);
    while spool.is_engaged() && !worker.handles.stop.load(Ordering::Acquire) {
        if !absorb_into_spool_tail(worker, spool, buf) {
            return;
        }
        if !drain_step(
            &worker.ctx,
            &worker.handles.stop,
            Some(slice),
            Some(&worker.handles.ring),
        ) {
            break;
        }
    }
}

/// Move every chunk the ring currently holds unsent onto the engaged spool's
/// tail, preserving FIFO. Non-blocking: it stops as soon as the ring is caught up
/// or the spool disengages under it.
fn absorb_into_spool_tail(worker: &EgressWorker, spool: &DiskSpool, buf: &mut Vec<u8>) -> bool {
    let admit = || !worker.handles.sends_closed.load(Ordering::Acquire);
    while let Some(pending) = worker.handles.ring.next_unsent(buf, Duration::ZERO) {
        if !admit() {
            return false;
        }
        let result = spool.try_spool_while(buf, pending.discontinuous, admit);
        if !admit() {
            return false;
        }
        match result {
            Ok(Some(_)) => worker.handles.ring.commit_absorbed(pending.seq),
            Ok(None) => return true,
            Err(e) => {
                cerastream_core::jlog!(Error, "spool write failed: {e}");
                worker.handles.ring.commit_absorbed(pending.seq);
            }
        }
    }
    admit()
}

/// Join `handle` but never past `deadline`; `false` when the deadline expired and
/// the thread was detached instead (§7.5).
#[cfg(test)]
pub(crate) fn join_bounded(
    handle: JoinHandle<()>,
    finished: &AtomicBool,
    deadline: Duration,
) -> bool {
    let start = Instant::now();
    while !finished.load(Ordering::Acquire) {
        if start.elapsed() >= deadline {
            cerastream_core::jlog!(
                Error,
                "egress worker did not finish within {deadline:?}; detaching"
            );
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = handle.join();
    true
}
