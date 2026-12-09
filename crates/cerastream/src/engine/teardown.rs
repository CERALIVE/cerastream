//! Session teardown — the ADR-0005 ordered unwind, and its BOUNDED variant.
//!
//! Extracted from the engine facade so the transactional config change (Todo 9)
//! has one place to reach for both shapes:
//!
//! * [`teardown_off_worker`] — the unchanged, UNBOUNDED unwind `stop`/`shutdown`
//!   use. It blocks for as long as the pipeline takes; the async worker stays
//!   free because the whole sequence runs on a `spawn_blocking` thread.
//! * [`super::Engine::teardown_bounded`] — the same unwind under a deadline. A config-change
//!   transaction cannot afford an unbounded phase: its whole point is a bound the
//!   orchestrator can size a timeout from. An overrun is NOT retried and does NOT
//!   fall through to building a replacement session — see [`TeardownTimeout`].
//!
//! # The stop tail
//!
//! The unwind additionally ends the stream ON AN ACCESS-UNIT BOUNDARY. Three
//! stages of this path used to discard already-encoded bytes at whatever offset
//! the teardown happened to land on, and a decoder reading the result reports the
//! final access unit as damaged (`corrupt input packet` under `ffmpeg -xerror`;
//! `error while decoding MB <x> <y>` from the H.264 decoder, silence from HEVC's).
//! A truncation that lands ON an access-unit boundary decodes clean, so the
//! requirement is a boundary, not byte-for-byte delivery:
//!
//! 1. **the muxer** — `set_state(Null)` with no EOS discards whatever `mpegtsmux`
//!    had not yet pushed, mid-packet;
//! 2. **the catch-up ring** — `close()` makes the worker leave `next_unsent` at
//!    once, dropping any chunk still queued;
//! 3. **the SRT socket** — libsrt's LIVE-mode `SRTO_LINGER` default is `{0, 0}`
//!    (`srtcore/socketconfig.h`), so `srt_close()` skips the drain loop at
//!    `srtcore/core.cpp::closeInternal` entirely and discards the send buffer.
//!
//! Each is now preceded by a BOUNDED drain ([`DRAIN_EOS_MS`], [`DRAIN_RING_MS`],
//! [`DRAIN_SEND_BUFFER_MS`]). Bounded is the whole design: an unbounded EOS wait
//! parks teardown forever behind one wedged capture element, and this same unwind
//! is what a live config change (a source switch, a composition disable) runs
//! inside a deadline the orchestrator has published.
//!
//! **`SRTO_LINGER` is deliberately NOT set**, and the explicit
//! [`drain_send_buffer`] poll is what replaces it. Three reasons, in order of
//! weight: `l_linger` is an integer **seconds** field, so the smallest non-zero
//! value is 1 s — an order of magnitude past the budget this path has; it applies
//! to EVERY `srt_close`, including the reconnect path, where discarding the
//! buffer is CORRECT (the ring replays it) and a stall is actively harmful; and it
//! waits on exactly the same `m_pSndBuffer->getCurrBufSize()` counter that
//! `SRTO_SNDDATA` reports, which the transport already exposes as
//! [`TransportStats::send_buf_pkts`](cerastream_transport::TransportStats) — so
//! polling it costs nothing new and buys millisecond granularity plus a deadline
//! this module owns. (cerastream reaches libsrt through its own FFI, never a
//! GStreamer `srtsink`, so there is no element property in play here at all.)

use std::io;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use cerastream_transport::Transport;

use super::egress::{join_bounded, EgressHandles, EGRESS_JOIN_DEADLINE_MS};
use super::Session;

/// How long to wait for EOS to travel the graph and leave `mpegtsmux` with a
/// complete final access unit in the appsink.
///
/// This is the one budget the engine actually spends, because the wait IS the
/// hardware encoder handing back the frames it was holding — exactly the frames
/// the old NULL transition threw away. Measured on a Rock 5B+ over ten sessions
/// spanning 1080p30/60 and 2160p30/60, H.264 and H.265, the whole stage costs
/// **136–304 ms**, so the ceiling is ~2x the worst observed case. It is a
/// CEILING, not a delay: the common path returns the moment the sink reports EOS,
/// and the ceiling only binds when a wedged element means EOS is never coming.
///
/// It is deliberately the largest of the three. Sizing it at the typical cost
/// instead would re-truncate precisely the configurations that are slowest to
/// drain, which is the defect this exists to fix.
pub(crate) const DRAIN_EOS_MS: u64 = 600;

/// How long to let the egress worker finish the chunks the EOS flush just handed
/// it. Short by construction: these are the last few kilobytes of one access
/// unit, and a link that cannot take them in this window is a link the longer
/// wait would not have saved either.
pub(crate) const DRAIN_RING_MS: u64 = 150;

/// How long to wait for libsrt's send buffer to empty before `srt_close`.
///
/// `SRTO_SNDDATA` counts packets the sender still holds, and a packet leaves that
/// buffer when the RECEIVER acknowledges it — so reaching zero is a delivery
/// receipt, not a hand-off to the kernel, and the floor is one ACK round trip
/// (SRT's ACK period is 10 ms). This is the largest of the three budgets for that
/// reason, and still inside "low hundreds of milliseconds".
pub(crate) const DRAIN_SEND_BUFFER_MS: u64 = 300;

/// Poll cadence shared by all three drains. Two milliseconds keeps the common
/// path's overshoot under the granularity of anything that measures it.
const DRAIN_POLL_MS: u64 = 2;

/// What one bounded drain achieved. Carried (rather than a bare `bool`) so the
/// teardown log distinguishes "there was nothing to wait for" from "we gave up",
/// which are the two readings an operator needs to tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    /// The condition was reached inside the deadline.
    Complete,
    /// The deadline expired with the condition unmet.
    TimedOut,
    /// There was nothing to drain, for a stated reason.
    Skipped(&'static str),
}

impl DrainOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::TimedOut => "TIMEOUT",
            Self::Skipped(reason) => reason,
        }
    }
}

/// A teardown that did not finish inside its deadline.
///
/// The engine retains the blocking task and its admission fence. There is no safe
/// way to abort a native NULL transition; only successful completion releases it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TeardownTimeout;

/// Poll for a drain outcome every [`DRAIN_POLL_MS`] until the budget elapses.
///
/// The outcome is checked BEFORE the first sleep, so a condition that is already
/// satisfied costs nothing — which is the common case for all three drains.
fn wait_until(
    deadline: Duration,
    mut outcome: impl FnMut() -> Option<DrainOutcome>,
    mut pause: impl FnMut(Duration),
) -> DrainOutcome {
    let start = Instant::now();
    let poll = Duration::from_millis(DRAIN_POLL_MS);
    loop {
        if let Some(outcome) = outcome() {
            return outcome;
        }
        if start.elapsed() >= deadline {
            return DrainOutcome::TimedOut;
        }
        pause(poll);
    }
}

/// Stage 1 — push EOS into the graph and wait, bounded, for the program appsink
/// to report it.
///
/// EOS is a DOWNSTREAM event, so `gst_bin_send_event` delivers it to the bin's
/// SOURCE elements and it then travels the whole graph. That is what makes
/// `mpegtsmux` flush a complete final access unit instead of leaving a partial
/// one behind when the NULL transition tears its pads down.
///
/// The appsink — not the bus — is the thing asked. The session's own `bus_loop`
/// owns that bus and is the only party allowed to pop it (the audio-level tap
/// rides the same drain), so a second reader here would race it for the message;
/// and `gst_app_sink_is_eos` answers the stronger question anyway, since it is
/// true only once no further sample can be pulled.
pub(crate) fn drain_pipeline_eos(
    pipeline: &gst::Pipeline,
    program_sink: &gst::Element,
    budget: EosBudget,
) -> io::Result<DrainOutcome> {
    let Some(appsink) = program_sink.downcast_ref::<gst_app::AppSink>() else {
        return Ok(DrainOutcome::Skipped("program sink is not an appsink"));
    };
    let (skipped, remaining) = match budget {
        EosBudget::Retained(deadline) => {
            if Instant::now() >= deadline {
                return Ok(DrainOutcome::TimedOut);
            }
            let pipeline = pipeline.clone();
            let appsink = appsink.clone();
            let (complete, receipt) = mpsc::sync_channel(1);
            // Sending EOS can hold the bin's state lock while waiting for a
            // source streaming task. Never make runtime shutdown join it.
            let _worker = thread::Builder::new()
                .name("program-eos".into())
                .spawn(move || {
                    let skipped = dispatch_eos(&pipeline, &appsink);
                    drop((pipeline, appsink));
                    let _retirement = complete.send(skipped);
                })?;
            let skipped = receipt
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(io::Error::other)?;
            (skipped, deadline.saturating_duration_since(Instant::now()))
        }
        EosBudget::Direct(wait) => (dispatch_eos(pipeline, appsink), wait),
    };
    Ok(skipped.unwrap_or_else(|| {
        wait_until(
            remaining,
            || appsink.is_eos().then_some(DrainOutcome::Complete),
            thread::sleep,
        )
    }))
}

pub(crate) enum EosBudget {
    /// A deadline shared by dispatch and drain, with a slot to quarantine on failure.
    Retained(Instant),
    /// The unretained unwind has no place to quarantine an outstanding send.
    Direct(Duration),
}

fn dispatch_eos(pipeline: &gst::Pipeline, appsink: &gst_app::AppSink) -> Option<DrainOutcome> {
    if appsink.is_eos() {
        return Some(DrainOutcome::Skipped("program sink already at EOS"));
    }
    (!pipeline.send_event(gst::event::Eos::new()))
        .then_some(DrainOutcome::Skipped("pipeline refused the EOS event"))
}

/// Stage 2 — let the egress worker send the chunks the EOS flush just produced,
/// before [`CatchUpRing::close`](super::catchup::CatchUpRing::close) makes it
/// abandon them.
///
/// A pending result can rewind retained bytes, even with zero unsent chunks.
/// Do not treat the link or the backlog as settled until the worker applies it.
pub(crate) fn drain_egress_ring(handles: &EgressHandles, deadline: Duration) -> DrainOutcome {
    wait_until(
        deadline,
        || {
            // Clearing the flag publishes both the link decision and any rewind.
            if handles.finished.load(Ordering::Acquire) {
                Some(DrainOutcome::Complete)
            } else if handles.reconnect_in_flight.load(Ordering::Acquire) {
                None
            } else if handles.terminal.load(Ordering::Acquire) {
                Some(DrainOutcome::Skipped("reconnect window spent"))
            } else if handles.down.load(Ordering::Acquire) {
                Some(DrainOutcome::Skipped("egress is down"))
            } else {
                (handles.ring.stats().backlog_chunks == 0).then_some(DrainOutcome::Complete)
            }
        },
        |poll| {
            #[cfg(test)]
            handles.reach_ring_drain_checkpoint();
            thread::sleep(poll);
        },
    )
}

/// Stage 3 — wait, bounded, for libsrt to have the peer's acknowledgement for
/// everything it accepted, so `srt_close` has nothing left to discard.
///
/// A transport that reports no send-buffer depth (RTMP and RIST both do; the
/// field is SRT-specific) has no equivalent signal to wait on, and an errored
/// `stats()` means the socket is already gone — both are `Skipped`, never a spent
/// deadline.
pub(crate) fn drain_send_buffer(transport: &dyn Transport, deadline: Duration) -> DrainOutcome {
    wait_until(
        deadline,
        || match transport.stats() {
            Ok(stats) => match stats.send_buf_pkts {
                Some(depth) => (depth <= 0).then_some(DrainOutcome::Complete),
                None => Some(DrainOutcome::Skipped(
                    "transport reports no send-buffer depth",
                )),
            },
            Err(_) => Some(DrainOutcome::Skipped("transport stats unavailable")),
        },
        thread::sleep,
    )
}

impl Session {
    /// Tear the session down in the ADR-0005 order: stop the bitrate loop, bring
    /// the pipeline to NULL (which ends the appsink → transport sends), then close
    /// the transport, then stop the bus reader.
    ///
    /// Each of the three discard points is preceded by its bounded drain, so the
    /// stream ends on an access-unit boundary (see the module header).
    pub(crate) fn teardown(&mut self) {
        self.cancel_reconnect();
        let _ = self.unwind(false);
    }

    /// Config-change has an outer deadline and retains this worker across timeout,
    /// so unlike ordinary stop it can keep ownership of an unfinished egress join.
    pub(super) fn teardown_retained(&mut self) -> bool {
        self.unwind(true)
    }

    fn unwind(&mut self, retain_egress: bool) -> bool {
        let eos_started = Instant::now();
        let eos_budget = Duration::from_millis(DRAIN_EOS_MS);
        let eos_budget = if retain_egress {
            EosBudget::Retained(eos_started + eos_budget)
        } else {
            EosBudget::Direct(eos_budget)
        };
        let mut released = true;
        // First: no native step opens on this graph, and every admitted one ends.
        self.native.retire(retain_egress);
        // Before anything else: a re-bind in flight opens nothing more on this graph and
        // ends its waits while the steps below run.
        if let Some(mix) = &self.audio_mix {
            mix.retire();
            #[cfg(test)]
            mix.reach("before-program-eos");
        }
        // FIRST, while the graph is still whole: flush the encoder/muxer tail. The
        // control threads below feed no media — they drive properties and pads —
        // but the allocation router and the NULL transition both tear down the
        // very pads EOS has to travel, so the flush cannot come after them.
        let eos = match drain_pipeline_eos(&self.pipeline, &self.program_sink, eos_budget) {
            Ok(outcome) => outcome,
            Err(error) => {
                // NULL would contend for the same native lock. Return the
                // still-owned session to its retirement slot for quarantine.
                cerastream_core::jlog!(
                    Error,
                    "teardown: native EOS dispatch unconfirmed ({error}); skipping pipeline NULL"
                );
                return false;
            }
        };
        let eos_ms = eos_started.elapsed().as_millis();
        #[cfg(test)]
        if let Some(mix) = &self.audio_mix {
            mix.reach("after-program-eos");
        }

        if let Some(router) = self.allocation_router.as_ref() {
            router.close();
        }
        self.audio_stop.store(true, Ordering::Release);
        if let Some(h) = self.audio_thread.take() {
            released &= h.join().is_ok();
        }
        self.bitrate_stop.store(true, Ordering::Release);
        if let Some(h) = self.bitrate_thread.take() {
            released &= h.join().is_ok();
        }
        // The bus stop flag goes up BEFORE the NULL transition so the flush a
        // NULL transition produces cannot be re-published as a spurious
        // runtime_error after a clean stop; the join still happens last.
        self.bus_stop.store(true, Ordering::Release);
        // An open under way would add a capture to a graph already at NULL.
        if let Some(mix) = &self.audio_mix {
            mix.wait_opened();
        }
        if let Some(capture) = &self.mic_release {
            released &= capture.join_native();
        }
        let null_requested = self.pipeline.set_state(gst::State::Null).is_ok();
        if retain_egress {
            let (result, current, _) = self.pipeline.state(gst::ClockTime::ZERO);
            if !null_requested || result.is_err() || current != gst::State::Null {
                return false;
            }
        }
        released &= null_requested;
        if let Some(mix) = &self.audio_mix {
            mix.close(&self.pipeline);
        }
        // The producer is stopped; retire the egress worker BEFORE closing the
        // transport. Order is load-bearing twice over: `transport.stop()` closes a
        // socket whose `SRTO_LINGER` is libsrt's LIVE-mode `{0, 0}` default and
        // DISCARDS whatever it still had buffered, so calling it under a live
        // worker throws away bytes the worker was about to account for; and the
        // join must be BOUNDED, because one blocking `srt_send` was measured at
        // ~2.0 s and `TimeoutStopSec` does not forgive. Closing the ring is what
        // makes the worker leave `next_unsent` at once — hence the drain first.
        let ring_started = Instant::now();
        let ring = drain_egress_ring(&self.egress, Duration::from_millis(DRAIN_RING_MS));
        let ring_ms = ring_started.elapsed().as_millis();
        self.egress.stop.store(true, Ordering::Release);
        self.egress.ring.close();
        #[cfg(test)]
        self.egress.reach_ring_drain_checkpoint();
        if let Some(h) = self.egress_thread.take() {
            if retain_egress {
                released &= h.join().is_ok();
            } else {
                join_bounded(
                    h,
                    &self.egress.finished,
                    Duration::from_millis(EGRESS_JOIN_DEADLINE_MS),
                );
            }
        }
        let sndbuf_started = Instant::now();
        let sndbuf = drain_send_buffer(
            self.transport.as_ref(),
            Duration::from_millis(DRAIN_SEND_BUFFER_MS),
        );
        let sndbuf_ms = sndbuf_started.elapsed().as_millis();
        cerastream_core::jlog!(
            Info,
            "teardown: stop tail  eos={}/{eos_ms}ms  ring={}/{ring_ms}ms  sndbuf={}/{sndbuf_ms}ms",
            eos.label(),
            ring.label(),
            sndbuf.label()
        );
        self.transport.stop();
        if let Some(h) = self.bus_thread.take() {
            released &= h.join().is_ok();
        }
        released
    }
}

/// Run a session's blocking [`Session::teardown`] (thread joins + the GStreamer
/// NULL transition + transport close) on a `spawn_blocking` thread, so the async
/// IPC worker that called `stop`/`shutdown` stays free to answer other RPCs. The
/// whole ADR-0005 ordered sequence (pipeline NULL → transport close) lives inside
/// the single closure, never split.
pub(crate) async fn teardown_off_worker(mut session: Session) {
    let _ = tokio::task::spawn_blocking(move || {
        session.teardown();
        drop(session);
        crate::memory_policy::after_session_drop();
    })
    .await;
}
