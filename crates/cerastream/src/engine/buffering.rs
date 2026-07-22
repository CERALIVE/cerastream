//! Egress-spool drain/buffering telemetry ticks and the spool builder, extracted
//! from the engine facade (E5, no behavior change).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;

use crate::spool::{DiskSpool, DrainStep, SpoolBudget};

use super::encode::streaming_status;
use super::{mark_chunk_discontinuous, Engine, Session};

/// Cadence for the periodic liveness `Status` heartbeat
/// ([`Engine::liveness_status_tick`]): 2 s, so a consumer observes the
/// `active_encode.frames_emitted` counter advance across two consecutive reads
/// within its freshness window. Matches CeraUI's health derivation contract (a
/// 5 s freshness threshold ⇒ stale = degraded).
pub(crate) const LIVENESS_HEARTBEAT_MS: u64 = 2000;

/// Heartbeat cadence for the buffering `Status` stream while the ring is engaged
/// — the 1 s SRT-stats cadence, so a long outage refreshes spooled/headroom
/// without spamming the bus.
pub(crate) const BUFFERING_HEARTBEAT_MS: u64 = 1000;

/// Spool usage (as a percent of the effective budget) at which the disk-usage
/// warning is raised.
pub(crate) const SPOOL_WARN_PERCENT: u64 = 80;

/// Whether spooled bytes have crossed the disk-usage warning threshold
/// ([`SPOOL_WARN_PERCENT`] of the effective budget). Always false at a 0 budget
/// (low-space: the ring is not accepting writes anyway).
pub(crate) fn spool_disk_warning(spooled: u64, budget: u64) -> bool {
    budget > 0 && spooled.saturating_mul(100) >= budget.saturating_mul(SPOOL_WARN_PERCENT)
}

impl Session {
    pub(crate) fn max_bps_kbps(&self) -> u32 {
        (self.max_bps.load(Ordering::Relaxed) / 1000).max(0) as u32
    }
}
/// How a single bounded drain batch ([`Engine::drain_tick`]) ended.
pub(crate) enum DrainBatch {
    /// The batch limit was hit with chunks still buffered — keep draining next tick.
    More,
    /// The ring caught up and the spool returned to live (replay complete).
    Done,
    /// A replay `transport.send` failed — re-buffer (the ring stays engaged) and
    /// re-request a reconnect.
    SendFailed,
    /// A spool read failed (disk error) — drop the rest of the ring and resume live.
    ReadFailed,
}

/// Chunks replayed per [`Engine::drain_tick`] call. Bounds the work one run-loop
/// iteration does so a large backlog drains across several ticks WITHOUT blocking
/// the loop long enough to starve the watchdog ping or SIGTERM handling. The
/// replayed buffers are the small TS chunks mpegtsmux emits, so a full batch is a
/// short burst of `transport.send`s on the recovered link.
pub(crate) const DRAIN_BATCH_CHUNKS: usize = 256;

impl Engine {
    pub(crate) fn build_spool(&self) -> Result<Option<Arc<DiskSpool>>, EngineError> {
        let (enabled, max_bytes, data_reserve_bytes, dir) = {
            let cfg = self.cfg.lock();
            (
                cfg.spool.enabled,
                cfg.spool.max_bytes,
                cfg.spool.data_reserve_bytes,
                cfg.spool.dir.clone(),
            )
        };
        if !enabled {
            return Ok(None);
        }
        let budget = SpoolBudget {
            max_bytes,
            data_reserve_bytes,
        };
        let spool = DiskSpool::open(PathBuf::from(dir), budget)
            .map_err(|e| EngineError::Internal(format!("spool open: {e}")))?;
        Ok(Some(Arc::new(spool)))
    }

    /// Replay the engaged spool back to the transport in ONE bounded batch — one
    /// per run-loop iteration ([`DRAIN_BATCH_CHUNKS`]) — so a large backlog drains
    /// over several ticks while the loop keeps petting the watchdog and answering
    /// SIGTERM. The first replayed TS packet of the session is marked discontinuous
    /// (Task 30); the spool stays engaged (appsink still buffers to the tail,
    /// preserving FIFO order) until the ring catches up, at which point
    /// [`DiskSpool::drain_next`] disengages it under the ring lock and the engine
    /// publishes a resumed-streaming status. A no-op unless a drain session is open
    /// (set by `reconnect_tick` on recovery). The blocking `transport.send`s run
    /// WITHOUT holding `inner`, mirroring `reconnect_tick`.
    pub fn drain_tick(&self) {
        let (transport, spool, mut first_packet, active_profile, active_encode) = {
            let inner = self.inner.lock();
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            if !session.draining {
                return;
            }
            let Some(spool) = session.spool.clone() else {
                return;
            };
            (
                Arc::clone(&session.transport),
                spool,
                session.drain_first_packet,
                session.active_profile.clone(),
                session.active_encode(),
            )
        };

        let mut result = DrainBatch::More;
        for _ in 0..DRAIN_BATCH_CHUNKS {
            match spool.drain_next() {
                Ok(DrainStep::Chunk(mut chunk)) => {
                    if first_packet {
                        mark_chunk_discontinuous(&mut chunk);
                        first_packet = false;
                    }
                    if transport.send(&chunk).is_err() {
                        result = DrainBatch::SendFailed;
                        break;
                    }
                }
                Ok(DrainStep::Done) => {
                    result = DrainBatch::Done;
                    break;
                }
                Err(e) => {
                    eprintln!("spool drain read failed: {e}");
                    result = DrainBatch::ReadFailed;
                    break;
                }
            }
        }

        if matches!(result, DrainBatch::ReadFailed) {
            spool.set_engaged(false);
        }
        {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                session.drain_first_packet = first_packet;
                if !matches!(result, DrainBatch::More) {
                    session.draining = false;
                }
                if matches!(result, DrainBatch::SendFailed) {
                    session.reconnect_request.store(true, Ordering::Release);
                }
            }
        }

        if matches!(result, DrainBatch::Done | DrainBatch::ReadFailed) {
            self.publish(streaming_status(None, active_profile, active_encode));
        }
    }

    /// Publish rate-limited egress-spool buffering telemetry (Task 32). Driven
    /// each supervision-loop iteration; emits a `Status` only on a state edge —
    /// the ring engaging (buffering starts) or draining (recovered), or a newly
    /// crossed disk-usage warning — or on the 1 s heartbeat while buffering, so
    /// the bus is never spammed (the SRT-stats cadence). A no-op with no session
    /// or no spool configured. Reads the ring snapshot WITHOUT holding `inner`
    /// across the spool locks, mirroring `drain_tick`.
    pub fn buffering_tick(&self) {
        let spool = {
            let inner = self.inner.lock();
            inner.session.as_ref().and_then(|s| s.spool.clone())
        };
        let Some(spool) = spool else {
            let mut st = self.buffering.lock();
            st.engaged = false;
            st.warning = false;
            return;
        };

        let engaged = spool.is_engaged();
        let spooled = spool.spooled_bytes();
        let budget = spool.effective_budget();
        let headroom = budget.saturating_sub(spooled);
        let warning = spool_disk_warning(spooled, budget);
        let now = self.now_ms();

        let publish = {
            let mut st = self.buffering.lock();
            let engage_edge = engaged && !st.engaged;
            let disengage_edge = !engaged && st.engaged;
            let warning_edge = engaged && warning && !st.warning;
            let heartbeat =
                engaged && now.saturating_sub(st.last_publish_ms) >= BUFFERING_HEARTBEAT_MS;
            let should = engage_edge || disengage_edge || warning_edge || heartbeat;
            if should {
                st.engaged = engaged;
                st.warning = engaged && warning;
                st.last_publish_ms = now;
            }
            should
        };

        if publish {
            self.publish(Event::buffering_status(engaged, spooled, headroom, warning));
        }
    }

    /// Publish a periodic streaming `Status` liveness heartbeat carrying the
    /// resolved `active_encode` (with the monotonic `frames_emitted` counter and
    /// `pipeline_playing`), so a consumer can detect frame advancement across two
    /// consecutive reads without waiting for a reconnect/start edge. A no-op with
    /// no active session; rate-limited to [`LIVENESS_HEARTBEAT_MS`]. Reads the
    /// session under `inner` and publishes outside the lock — `active_encode()`'s
    /// reads (the cached pipeline state and the relaxed liveness counter) are
    /// non-blocking.
    pub fn liveness_status_tick(&self) {
        let now = self.now_ms();
        if now.saturating_sub(self.liveness_heartbeat_ms.load(Ordering::Relaxed))
            < LIVENESS_HEARTBEAT_MS
        {
            return;
        }
        let status = {
            let inner = self.inner.lock();
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            streaming_status(
                Some(session.active.clone()),
                session.active_profile.clone(),
                session.active_encode(),
            )
        };
        self.liveness_heartbeat_ms.store(now, Ordering::Relaxed);
        self.publish(status);
    }
}
