//! Transport concern extracted from the engine facade (E4).
//!
//! Owns SRT transport resolution/config and the in-process reconnect episode the
//! exclusive egress worker drives after a send failure ([`reconnect_step`]). As a
//! child module it reaches the engine's private session state directly; the
//! backoff/attempt policy itself stays in [`cerastream_transport::reconnect`].

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cerastream_core::config::RelayProtocol;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StartParams;
use cerastream_transport::reconnect::{
    reason_is_permanent, ReconnectEpisode, ReconnectOutcome, ReconnectState, ReconnectStep,
};
use cerastream_transport::{
    make_transport, ReconnectCancel, RelayProtocol as TransportProtocol, Transport,
    TransportConfig, TransportError,
};

use super::egress::EgressCtx;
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

/// The transport-reconnect arm the egress worker drives after a send failure: it
/// borrows exactly what one `stop`→`start` attempt needs. The backoff/attempt
/// policy itself stays in `cerastream_transport::reconnect` (the ported
/// [`ReconnectEpisode`]).
pub(crate) struct ReconnectArm<'a> {
    pub(crate) transport: &'a Arc<dyn Transport>,
    pub(crate) cfg: &'a TransportConfig,
    pub(crate) episode: &'a mut ReconnectEpisode,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EgressReconnectOutcome {
    Recovered,
    Finished(ReconnectOutcome),
}

impl ReconnectArm<'_> {
    pub(crate) fn poll(
        self,
        now_ms: u64,
        alarm_depth: &mut Option<i32>,
        cancel: &ReconnectCancel,
    ) -> Option<EgressReconnectOutcome> {
        if cancel.check().is_err() {
            self.episode.end();
            return None;
        }
        match self.episode.poll(now_ms) {
            ReconnectStep::Wait => None,
            ReconnectStep::Exhausted { attempts } => {
                alarm_depth.take();
                Some(EgressReconnectOutcome::Finished(
                    ReconnectOutcome::Exhausted { attempts },
                ))
            }
            ReconnectStep::Attempt => {
                // Only the detector's original socket gets this one deadline check.
                // SRT bstats rejects disconnected/broken sockets; an absent depth
                // is unknown, never an empty buffer. Reduction is not proof of ACKs.
                if let Some(depth_at_alarm) = alarm_depth.take() {
                    if let Ok(stats) = self.transport.stats() {
                        if stats
                            .send_buf_pkts
                            .is_some_and(|depth| depth >= 0 && depth < depth_at_alarm)
                        {
                            self.episode.succeeded();
                            cerastream_core::jlog!(
                                Info,
                                "egress reconnect cancelled: original socket connected and \
                                 backlog reduced; alarm_depth={depth_at_alarm} \
                                 deadline_depth={:?}",
                                stats.send_buf_pkts
                            );
                            return Some(EgressReconnectOutcome::Recovered);
                        }
                    }
                }
                self.attempt(cancel).map(EgressReconnectOutcome::Finished)
            }
        }
    }

    /// Run exactly ONE transport reconnect attempt. Returns `Some` when the
    /// episode ended, `None` to retry on a later worker iteration.
    ///
    /// It deliberately does NOT touch frame liveness. ADR-0009 §7 makes a real
    /// successful `transport.send` the only thing that records egress liveness —
    /// a strictly stronger reading of ADR-0005's "re-arm on `Reconnected`", since
    /// a socket that connects and then immediately fails again must not buy the
    /// stream another watchdog window.
    ///
    /// Starting a replacement DISCARDS whatever the original SRT socket had buffered (the live
    /// transtype sets `SRTO_LINGER = 0`); the catch-up ring is what makes that
    /// survivable, because it still holds those chunks and replays them.
    pub(crate) fn attempt(self, cancel: &ReconnectCancel) -> Option<ReconnectOutcome> {
        match self.transport.reconnect(self.cfg, cancel) {
            Ok(()) => {
                let attempts = self.episode.attempt_count();
                self.episode.succeeded();
                Some(ReconnectOutcome::Reconnected { attempts })
            }
            Err(TransportError::ReconnectCancelled) => {
                self.episode.end();
                None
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

/// Advance the in-process transport reconnect by AT MOST ONE connect attempt.
///
/// Runs on the exclusive egress worker (ADR-0009 §7.2 — nothing else in the
/// process may replace a live session's transport). Backoff is a deadline in
/// [`ReconnectEpisode`], never a sleep; dialing runs outside the engine lock.
///
/// Two ADR-0009 corrections live here:
///
/// * §9.3 — a `Reconnected` outcome publishes NOTHING. The resume is announced by
///   the worker's first genuinely successful `transport.send`, so the event means
///   what CeraUI already renders it to mean.
/// * §9.1 — an `Exhausted`/`Permanent` outcome latches `egress_terminal`. The
///   `Failed` short-circuit itself is untouched (an ADR-0005 constraint); the
///   escalation is added BESIDE it, and it is what stops the zombie: with the
///   worker no longer sending and no longer recording liveness, the stall window
///   runs out and the watchdog/systemd backstop fires for real.
pub(crate) fn reconnect_step(
    ctx: &EgressCtx,
    alarm_depth: &mut Option<i32>,
    cancel: &Arc<ReconnectCancel>,
) -> Option<EgressReconnectOutcome> {
    let now_ms = ctx.now_ms();
    let (transport, cfg, mut episode, spool) = {
        let mut inner = ctx.inner.lock();
        let session = inner.session.as_mut()?;
        if !Arc::ptr_eq(&session.egress.reconnect_cancel, cancel) {
            return None;
        }
        let requested = session.reconnect_request.swap(false, Ordering::AcqRel);
        // A prior episode already exhausted the window: the backstop owns
        // recovery from here, and re-arming would reset it (begin()).
        if session.reconnect.state() == ReconnectState::Failed {
            session.egress.terminal.store(true, Ordering::Release);
            return None;
        }
        if requested {
            session.reconnect.begin();
        }
        if !session.reconnect.is_active() {
            return None;
        }
        (
            Arc::clone(&session.transport),
            session.transport_cfg.clone(),
            session.reconnect,
            session.spool.clone(),
        )
    };

    let outcome = ReconnectArm {
        transport: &transport,
        cfg: &cfg,
        episode: &mut episode,
    }
    .poll(now_ms, alarm_depth, cancel);

    // A successful reconnect with a disk spool that engaged BEHIND the ring opens
    // a drain session: that tier holds the older content, so the worker replays it
    // before the ring's. The spool stays engaged until it catches up, preserving
    // FIFO order against anything still arriving.
    let sender_ready = matches!(
        outcome,
        Some(EgressReconnectOutcome::Recovered)
            | Some(EgressReconnectOutcome::Finished(
                ReconnectOutcome::Reconnected { .. }
            ))
    );
    let start_drain = sender_ready && spool.as_ref().is_some_and(|s| s.is_engaged());
    let mut inner = ctx.inner.lock();
    let Some(session) = inner
        .session
        .as_mut()
        .filter(|session| Arc::ptr_eq(&session.egress.reconnect_cancel, cancel))
    else {
        // Stop can take the session after the socket became usable. Only its
        // own worker gets that success, so it can flush without a live writeback.
        return outcome.filter(|_| sender_ready);
    };
    session.reconnect = episode;
    if start_drain {
        session.draining = true;
        session.drain_first_packet = true;
    }

    let outcome = outcome?;
    if matches!(
        outcome,
        EgressReconnectOutcome::Finished(
            ReconnectOutcome::Exhausted { .. } | ReconnectOutcome::Permanent { .. }
        )
    ) {
        session.egress.terminal.store(true, Ordering::Release);
        ctx.publish(Event::Error {
            seq: 0,
            code: ProcessErrorCode::SrtConnectionLost,
            source: ProcessErrorSource::Engine,
            reason: Some(
                "transport reconnect exhausted; egress is terminal and no longer records \
                 liveness — deferring to the watchdog restart"
                    .to_string(),
            ),
            selected: false,
            capture_cause: None,
        });
    }
    Some(outcome)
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
        #[cfg(test)]
        if let Some(transport) = self
            .mic_proof
            .as_ref()
            .and_then(|proof| proof.synthetic_transport.clone())
        {
            return Ok(transport);
        }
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

    /// Drive ONE reconnect step against the live session.
    ///
    /// ADR-0009 §7.6 took every egress action off the `run` supervision loop, so
    /// production reaches [`reconnect_step`] from the egress worker instead. This
    /// shim carries no logic of its own; it exists so a caller holding only an
    /// `Engine` — the coordination tests — drives byte-for-byte the same code.
    #[cfg(test)]
    pub fn reconnect_tick(&self) -> Option<ReconnectOutcome> {
        let cancel = Arc::clone(&self.inner.lock().session.as_ref()?.egress.reconnect_cancel);
        match reconnect_step(&self.egress_ctx(), &mut None, &cancel) {
            Some(EgressReconnectOutcome::Finished(outcome)) => Some(outcome),
            Some(EgressReconnectOutcome::Recovered) | None => None,
        }
    }
}
