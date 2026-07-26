//! Transport concern extracted from the engine facade (E4, no behavior change).
//!
//! Owns SRT transport resolution/config and the in-process reconnect episode the
//! supervision loop drives after a send failure ([`Engine::reconnect_tick`]). As a
//! child module it reaches the engine's private session state directly; the
//! backoff/attempt policy itself stays in [`cerastream_transport::reconnect`].

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cerastream_core::config::RelayProtocol;
use cerastream_core::liveness::FrameLiveness;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StartParams;
use cerastream_transport::reconnect::{
    reason_is_permanent, ReconnectEpisode, ReconnectOutcome, ReconnectState, ReconnectStep,
};
use cerastream_transport::{
    make_transport, RelayProtocol as TransportProtocol, Transport, TransportConfig,
};

use super::encode::streaming_status;
use super::{reconnect_reject_reason, Engine};

// === FREE ITEMS ===
/// Bridge the config relay protocol onto the transport seam's enum (two distinct
/// crates, identical variant set).
pub(crate) fn map_protocol(protocol: RelayProtocol) -> TransportProtocol {
    match protocol {
        RelayProtocol::Srtla => TransportProtocol::Srtla,
        RelayProtocol::Srt => TransportProtocol::Srt,
        RelayProtocol::Rist => TransportProtocol::Rist,
    }
}

/// The transport-reconnect arm the supervision loop drives after a send failure:
/// it borrows exactly what one `stop`→`start` attempt needs and re-arms frame
/// liveness on success. The backoff/attempt policy itself stays in
/// `cerastream_transport::reconnect` (the ported [`ReconnectEpisode`]).
pub(crate) struct ReconnectArm<'a> {
    pub(crate) transport: &'a Arc<dyn Transport>,
    pub(crate) cfg: &'a TransportConfig,
    pub(crate) episode: &'a mut ReconnectEpisode,
    pub(crate) liveness: &'a FrameLiveness,
}

impl ReconnectArm<'_> {
    /// Run exactly ONE `stop`→`start` connect attempt. Returns `Some` when the
    /// episode ended, `None` to retry on a later supervision tick.
    ///
    /// A successful reconnect records a liveness tick at `now_ms` so the watchdog
    /// stops withholding and the flow gets a fresh stall window; a permanent
    /// reject leaves liveness stalled so the watchdog/systemd path owns recovery.
    pub(crate) fn attempt(self, now_ms: u64) -> Option<ReconnectOutcome> {
        self.transport.stop();
        match self.transport.start(self.cfg) {
            Ok(()) => {
                let attempts = self.episode.attempt_count();
                self.episode.succeeded();
                self.liveness.record(now_ms);
                Some(ReconnectOutcome::Reconnected { attempts })
            }
            Err(e) => {
                let reason = reconnect_reject_reason(&e);
                if reason_is_permanent(reason) {
                    self.episode.end();
                    Some(ReconnectOutcome::Permanent { reason })
                } else {
                    None
                }
            }
        }
    }
}

// === IMPL ENGINE (methods) ===
impl Engine {
    pub(crate) fn transport_config(&self, params: &StartParams) -> TransportConfig {
        let mut cfg = TransportConfig::new(params.srt.host.clone(), params.srt.port)
            .with_latency_ms(params.srt.latency_ms as i32);
        if let Some(max) = params.srt.latency_max_ms {
            cfg = cfg.with_latency_max_ms(max);
        }
        if let Some(id) = &params.srt.streamid {
            cfg = cfg.with_stream_id(id.clone());
        }
        if params.srt.reduced_packet_size == Some(true) {
            cfg = cfg.reduced_packet_size();
        }
        if let Some(filter) = &params.srt.fec {
            cfg = cfg
                .with_fec(filter.clone())
                .with_receiver_supports_fec(params.srt.receiver_supports_fec);
        }
        cfg
    }

    /// Resolve and instantiate the transport for the configured relay protocol,
    /// WITHOUT connecting: the blocking `start`/connect is offloaded to a
    /// `spawn_blocking` thread by [`EngineControl::start`] (C4), since on a flaky
    /// link the SRT/SRTLA handshake can stall the async worker for seconds.
    pub(crate) fn make_transport_unconnected(&self) -> Result<Arc<dyn Transport>, EngineError> {
        // The relay protocol is a device config setting (CeraUI's relay.schema.ts),
        // so the engine resolves the transport through the one make_transport seam
        // rather than naming a concrete one. `rist` resolves only when built
        // --features rist; otherwise it surfaces a typed NotImplemented here.
        let protocol = self.cfg.lock().srt.relay_protocol;
        let proto = map_protocol(protocol);
        let transport = make_transport(proto)
            .map_err(|e| EngineError::Internal(format!("{proto} transport unavailable: {e}")))?;
        Ok(Arc::from(transport))
    }

    /// Advance the in-process transport reconnect by AT MOST ONE connect attempt,
    /// so a transient drop recovers without waiting for the watchdog→systemd
    /// restart. A spent bounded window (or a permanent reject) surfaces a terminal
    /// error and defers to the watchdog/systemd backstop.
    ///
    /// Driven from the `run` supervision loop (no extra thread) and therefore
    /// NON-BLOCKING: the backoff is a deadline carried in the session's
    /// [`ReconnectEpisode`], never a sleep. The whole bounded window is ~181 s —
    /// far past both `WatchdogSec=90` and the default 90 s `TimeoutStopSec` — so
    /// sleeping it out here would starve the watchdog ping and swallow SIGTERM on
    /// the one thread responsible for both.
    pub fn reconnect_tick(&self) {
        let now_ms = self.now_ms();
        let (transport, cfg, mut episode, liveness, spool, active_profile, active_encode) = {
            let mut inner = self.inner.lock();
            let Some(session) = inner.session.as_mut() else {
                return;
            };
            let requested = session.reconnect_request.swap(false, Ordering::AcqRel);
            // A prior episode already exhausted the window: the backstop owns
            // recovery from here, and re-arming would reset it (begin()).
            if session.reconnect.state() == ReconnectState::Failed {
                return;
            }
            if requested {
                session.reconnect.begin();
            }
            if !session.reconnect.is_active() {
                return;
            }
            (
                Arc::clone(&session.transport),
                session.transport_cfg.clone(),
                session.reconnect,
                Arc::clone(&session.liveness),
                session.spool.clone(),
                session.active_profile.clone(),
                session.active_encode(),
            )
        };

        let outcome = match episode.poll(now_ms) {
            ReconnectStep::Wait => None,
            ReconnectStep::Exhausted { attempts } => Some(ReconnectOutcome::Exhausted { attempts }),
            ReconnectStep::Attempt => ReconnectArm {
                transport: &transport,
                cfg: &cfg,
                episode: &mut episode,
                liveness: &liveness,
            }
            .attempt(now_ms),
        };

        // A successful reconnect with a ring that buffered while every link was
        // down opens a drain session: the bounded `drain_tick` replays it (so the
        // run loop and the watchdog ping stay live during a big flush) and
        // disengages once it catches up. Keep the ring engaged for now so the
        // appsink keeps buffering new chunks at the tail, preserving FIFO order.
        let start_drain = matches!(outcome, Some(ReconnectOutcome::Reconnected { .. }))
            && spool.as_ref().is_some_and(|s| s.is_engaged());
        {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                session.reconnect = episode;
                if start_drain {
                    session.draining = true;
                    session.drain_first_packet = true;
                }
            }
        }

        let Some(outcome) = outcome else {
            return;
        };
        match outcome {
            ReconnectOutcome::Reconnected { .. } => {
                self.publish(streaming_status(None, active_profile, active_encode));
            }
            ReconnectOutcome::Exhausted { .. } | ReconnectOutcome::Permanent { .. } => {
                self.publish(Event::Error {
                    seq: 0,
                    code: ProcessErrorCode::SrtConnectionLost,
                    source: ProcessErrorSource::Engine,
                    reason: Some(
                        "transport reconnect exhausted; deferring to watchdog restart".to_string(),
                    ),
                });
            }
        }
    }
}
