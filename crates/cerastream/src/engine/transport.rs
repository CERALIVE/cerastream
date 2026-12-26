//! Transport concern extracted from the engine facade (E4).
//!
//! Owns SRT transport resolution/config and the in-process reconnect episode the
//! exclusive egress worker drives after a send failure ([`EgressCtx::reconnect_step`]). As a
//! child module it reaches the engine's private session state directly; the
//! backoff/attempt policy itself stays in [`cerastream_transport::reconnect`].

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cerastream_core::config::RelayProtocol;
use cerastream_core::liveness::DEFAULT_STALL_MS;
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
use super::reconnect_watchdog::{RetryProgress, RECONNECT_IO_PROGRESS_MS};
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
/// borrows exactly what one replacement attempt needs. The backoff/attempt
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
    #[cfg(test)]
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
            ReconnectStep::Attempt => self.recheck_or_attempt(alarm_depth, cancel),
        }
    }

    fn recheck_or_attempt(
        self,
        alarm_depth: &mut Option<i32>,
        cancel: &ReconnectCancel,
    ) -> Option<EgressReconnectOutcome> {
        if cancel.check().is_err() {
            self.episode.end();
            return None;
        }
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

impl EgressCtx {
    /// Advance one reconnect poll for this worker's session. Backoff never sleeps;
    /// the transport attempt runs outside `inner` so supervision can expire it.
    pub(crate) fn reconnect_step(
        &self,
        cancel: &Arc<ReconnectCancel>,
        alarm_depth: &mut Option<i32>,
        now_ms: impl Fn() -> u64,
    ) -> Option<EgressReconnectOutcome> {
        let (transport, cfg, mut episode, spool) = {
            let mut inner = self.inner.lock();
            let session = inner
                .session
                .as_mut()
                .filter(|s| Arc::ptr_eq(&s.egress.reconnect_cancel, cancel))?;
            if cancel.check().is_err() {
                session.reconnect.end();
                session.reconnect_watchdog.clear();
                return None;
            }
            let requested = session.reconnect_request.swap(false, Ordering::AcqRel);
            // A prior episode already exhausted the window: the backstop owns
            // recovery from here, and re-arming would reset it (begin()).
            if session.reconnect.state() == ReconnectState::Failed {
                session.egress.terminal.store(true, Ordering::Release);
                return None;
            }
            if session.egress.terminal.load(Ordering::Acquire) {
                return None;
            }
            if requested {
                session.reconnect.begin();
            }
            if !session.reconnect.is_active() {
                return None;
            }
            let now_ms = now_ms();
            let step = session.reconnect.poll(now_ms);
            let until_ms = match step {
                ReconnectStep::Wait => {
                    // Repeated polls cannot extend an unchanged backoff.
                    let due_ms = session.reconnect.next_attempt_at_ms()?;
                    session.reconnect_watchdog.observe(
                        session.liveness.count(),
                        RetryProgress::RetryUntil(due_ms.saturating_add(DEFAULT_STALL_MS)),
                    );
                    return None;
                }
                ReconnectStep::Attempt => now_ms.saturating_add(RECONNECT_IO_PROGRESS_MS),
                ReconnectStep::Exhausted { attempts } => {
                    let outcome = ReconnectOutcome::Exhausted { attempts };
                    session.egress.terminal.store(true, Ordering::Release);
                    alarm_depth.take();
                    self.publish_reconnect_terminal();
                    return Some(EgressReconnectOutcome::Finished(outcome));
                }
            };
            session.reconnect_watchdog.observe(
                session.liveness.count(),
                RetryProgress::RetryUntil(until_ms),
            );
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
        .recheck_or_attempt(alarm_depth, cancel);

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
        let mut inner = self.inner.lock();
        let Some(session) = inner
            .session
            .as_mut()
            .filter(|s| Arc::ptr_eq(&s.egress.reconnect_cancel, cancel))
        else {
            // Stop may have taken ownership after publication. The old worker
            // still needs that sender for the tail, but may not update live state.
            return outcome.filter(|_| sender_ready);
        };
        if cancel.check().is_err() || (outcome.is_none() && !episode.is_active()) {
            session.reconnect.end();
            session.reconnect_watchdog.clear();
            return outcome.filter(|_| sender_ready);
        }
        session.reconnect = episode;
        if sender_ready {
            session.reconnect_watchdog.observe(
                session.liveness.count(),
                RetryProgress::FirstSendUntil(now_ms().saturating_add(DEFAULT_STALL_MS)),
            );
        }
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
            self.publish_reconnect_terminal();
        }
        Some(outcome)
    }

    fn publish_reconnect_terminal(&self) {
        self.publish(Event::Error {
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
}

// === IMPL ENGINE (methods) ===
impl Engine {
    pub(crate) fn transport_config(&self, params: &StartParams) -> TransportConfig {
        let mut cfg = TransportConfig::new(params.srt.host.clone(), params.srt.port)
            .with_latency_ms(params.srt.latency_ms as i32);
        // A fresh offer lets SRT discard late packets already removed from disk.
        cfg.limit_send_wait = !self.cfg.lock().spool.enabled;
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

    /// The configured relay protocol. Read through here, the settings lock is never held on.
    pub(super) fn relay_protocol(&self) -> RelayProtocol {
        self.cfg.lock().srt.relay_protocol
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
        let proto = map_protocol(self.relay_protocol());
        let transport = make_transport(proto)
            .map_err(|e| EngineError::Internal(format!("{proto} transport unavailable: {e}")))?;
        Ok(Arc::from(transport))
    }

    /// Drive ONE reconnect step against the live session.
    ///
    /// ADR-0009 §7.6 took every egress action off the `run` supervision loop, so
    /// production reaches [`EgressCtx::reconnect_step`] from the egress worker instead. This
    /// shim carries no logic of its own; it exists so a caller holding only an
    /// `Engine` — the coordination tests — drives byte-for-byte the same code.
    #[cfg(test)]
    pub fn reconnect_tick(&self) -> Option<ReconnectOutcome> {
        let ctx = self.egress_ctx();
        let cancel = Arc::clone(&self.inner.lock().session.as_ref()?.egress.reconnect_cancel);
        match ctx.reconnect_step(&cancel, &mut None, || ctx.now_ms()) {
            Some(EgressReconnectOutcome::Finished(outcome)) => Some(outcome),
            Some(EgressReconnectOutcome::Recovered) | None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use cerastream_core::config::Config;
    use cerastream_hal::HardwareKind;
    use cerastream_ipc::engine::EngineControl;
    use cerastream_transport::TransportStats;
    use parking_lot::Mutex;

    use super::super::Session;
    use super::*;

    /// What a Start asked of its transport, in order.
    #[derive(Debug, PartialEq)]
    enum Call {
        Floor(u32),
        Connect,
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<Call>>);

    impl Transport for Recorder {
        fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
            self.0.lock().push(Call::Connect);
            Ok(())
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            Ok(payload.len())
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            // Err every tick keeps the bitrate loop off the fake (`identity`)
            // encoder, so the Start's own calls are the only ones recorded.
            Err(TransportError::NotConnected)
        }
        fn set_input_rate_floor(&self, kbps: u32) {
            self.0.lock().push(Call::Floor(kbps));
        }
        fn stop(&self) {}
    }

    /// A transcode Start floors SRT's pacing at the session's ceiling (where the
    /// adaptive target begins) before it connects, so a dark first second cannot
    /// queue the frames behind libsrt's low first estimate: the Rock HDMI fault.
    /// Passthrough has no target to follow and keeps libsrt's measured pacing.
    #[tokio::test]
    async fn a_transcode_start_floors_srt_pacing_at_its_ceiling_before_connecting() {
        gstreamer::init().unwrap();
        let params: StartParams = serde_json::from_value(serde_json::json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 2000},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        }))
        .unwrap();
        for (passthrough, expected) in [
            (false, vec![Call::Floor(6_000), Call::Connect]),
            (true, vec![Call::Connect]),
        ] {
            let engine = Engine::new(Config::default(), HardwareKind::Generic);
            let transport = Arc::new(Recorder::default());
            let session_transport = Arc::clone(&transport);
            engine.set_test_session_factory(Arc::new(move || {
                let transport: Arc<dyn Transport> = session_transport.clone();
                Ok(if passthrough {
                    Session::fake_passthrough(transport)
                } else {
                    Session::fake(transport)
                })
            }));
            engine.start(params.clone()).await.unwrap();
            let calls = std::mem::take(&mut *transport.0.lock());
            engine.stop(None).await.unwrap();
            assert_eq!(calls, expected, "passthrough={passthrough}");
        }
    }
}
