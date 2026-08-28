//! Stream start/stop lifecycle extracted from the session concern (E5, no
//! behavior change).
//!
//! Owns the `start`/`stop` bodies the facade's trait methods delegate to, plus
//! the per-session control-thread spawn. As a child module it reaches the
//! engine's private session state and the sibling concern helpers directly.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_bitrate::BalancerRunner;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    BalancerAlgorithm, StartParams, StartResult, StopParams, StopResult, StreamState,
};
use cerastream_transport::PAYLOAD_FULL;

use crate::audio::{resolve_audio_plan, AudioPlan};

use super::audio::audio_actuator_loop;
use super::capture_rebind::bus_error::CaptureErrorRouter;
use super::capture_resilience::{capture_degraded_notice, capture_degraded_selected_notice};
use super::egress::{egress_loop, EgressWorker};
use super::encode::{set_encoder_bitrate, streaming_status};
use super::pipeline::{bitrate_config, bitrate_loop, bus_loop, kbps_to_bps_i32};
use super::preview_leg::CaptureLeaseError;
use super::{teardown_off_worker, Engine, Session};

impl Engine {
    pub(crate) async fn start_impl(&self, params: StartParams) -> Result<StartResult, EngineError> {
        // Serialize against stop()/shutdown() for this whole call so neither the
        // build nor the offloaded connect/play can interleave with a teardown
        // (C2/C4). Held until start returns; legal across the spawn_blocking awaits
        // below because it is a tokio (not std) guard.
        let _lifecycle = self.lifecycle.lock().await;
        self.start_locked(params).await
    }

    /// The `start` body, with the caller ALREADY holding `lifecycle`. Split out so
    /// the config-change transaction can rebuild a session through the same proven
    /// path (device handoff → connect → PLAYING → threads) without re-entering the
    /// mutex it is itself holding. Behaviour is byte-identical to the old inline body.
    pub(crate) async fn start_locked(
        &self,
        params: StartParams,
    ) -> Result<StartResult, EngineError> {
        {
            // Session presence AND state are claimed under ONE lock: a concurrent
            // start that already moved to Starting (but has not committed its
            // session yet) must be rejected here, or both calls build a pipeline
            // and the loser's runs forever with no owner (TOCTOU).
            let mut inner = self.inner.lock();
            if inner.session.is_some() || inner.state != StreamState::Idle {
                return Err(EngineError::AlreadyStreaming);
            }
            inner.state = StreamState::Starting;
        }
        self.publish(Event::status(StreamState::Starting, false, None));

        let algo = params.bitrate.balancer;
        let fail_idle = |engine: &Self, err: EngineError| {
            // Re-arm the idle preview off the now-released device (leave_session
            // rebuilds it if a consumer is still connected) on every start-failure
            // path, mirroring the clean-stop teardown.
            engine.preview_leg.leave_session();
            // Return the audio-meter sidecar to the device on every post-handoff
            // failure (a no-op/fenced when the handoff never advanced past idle).
            engine.audio_meter_confirm_stream(false);
            engine.inner.lock().state = StreamState::Idle;
            engine.publish(Event::status(StreamState::Idle, false, None));
            err
        };
        // Release the capture device from any idle-preview pipeline BEFORE the
        // program graph opens it (Todo 58 device handoff). A bounded NULL join: if
        // the idle pipeline does not release the device in time we fail the start
        // closed rather than racing into a probable V4L2 EBUSY (Todo 10 items 2+6).
        // Symmetric with the leave_session on stop/shutdown/failure.
        if let Err(CaptureLeaseError::SuspendTimeout) = self.preview_leg.enter_session() {
            return Err(fail_idle(
                self,
                EngineError::Internal(
                    "idle preview did not release the capture device within the bound".to_string(),
                ),
            ));
        }
        // Release the always-on audio meter's idle sidecar BEFORE the program graph
        // opens the same ALSA device (ADR-0007 acknowledged handoff), naming the card
        // so the meter holds it reserved for the whole launch instead of being free to
        // retake it a tick later. A failure here is typed `audio.device_busy` — the
        // sidecar could not be confirmed released, so opening the program audio leg
        // would race into an EBUSY.
        if let Err(code) = self.audio_meter_begin_stream(planned_alsa_device(&params).as_deref()) {
            return Err(fail_idle(self, EngineError::Internal(code.to_string())));
        }
        let mut session = match self.make_session(&params) {
            Ok(s) => s,
            Err(e) => return Err(fail_idle(self, e)),
        };

        // Offload the transport connect off the async worker: the SRT/SRTLA
        // handshake can block for seconds on a flaky link, and every other IPC
        // call (and the watchdog ping) must stay answerable meanwhile. The
        // unconnected transport was made in build_session; we connect it here.
        let tcfg = self.transport_config(&params);
        let connect_transport = Arc::clone(&session.transport);
        let connected = match tokio::task::spawn_blocking(move || connect_transport.start(&tcfg))
            .await
        {
            Ok(res) => res.map_err(|e| EngineError::Internal(format!("transport connect: {e}"))),
            Err(join) => Err(EngineError::Internal(format!(
                "connect task failed: {join}"
            ))),
        };
        if let Err(e) = connected {
            return Err(fail_idle(self, e));
        }

        // Offload the PLAYING transition + its up-to-5 s state wait the same way.
        let play_pipeline = session.pipeline.clone();
        let played = match tokio::task::spawn_blocking(move || {
            play_pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| EngineError::Internal(format!("set PLAYING: {e}")))?;
            let (res, _, _) = play_pipeline.state(gst::ClockTime::from_seconds(5));
            res.map_err(|e| EngineError::Internal(format!("pipeline did not reach PLAYING: {e}")))
        })
        .await
        {
            Ok(res) => res,
            Err(join) => Err(EngineError::Internal(format!("play task failed: {join}"))),
        };
        if let Err(e) = played {
            // ADR-0005 teardown order (pipeline NULL → transport close) stays in
            // ONE closure so the half-started session is unwound off the worker.
            let null_pipeline = session.pipeline.clone();
            let null_transport = Arc::clone(&session.transport);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = null_pipeline.set_state(gst::State::Null);
                null_transport.stop();
            })
            .await;
            return Err(fail_idle(self, e));
        }

        // The program pipeline reached PLAYING and holds the ALSA device: confirm
        // the audio-meter handoff so the lease moves to Active (streaming leg owner),
        // naming the card it opened so the meter attributes its levels correctly.
        self.audio_meter_set_streaming_device(
            session
                .audio
                .as_ref()
                .map(|branch| branch.lock().device().to_string()),
        );
        self.audio_meter_confirm_stream(true);

        self.spawn_threads(&mut session, algo);

        let active = session.active.clone();
        let active_profile = session.active_profile.clone();
        let active_encode = session.active_encode();
        let preview_realized = session.preview_encoder_realized();
        // A signal-less leg degraded at start: the stream reached PLAYING on the
        // remaining legs, so surface each dropped input as a non-fatal notice
        // (degraded, not dead) once the streaming status is out.
        let degraded = session.degraded_inputs.clone();
        let degraded_selected = session
            .rebind
            .as_ref()
            .and_then(|c| c.degraded_selected.clone());
        let session_id;
        {
            let mut inner = self.inner.lock();
            inner.counter += 1;
            session_id = format!("cs-{}", inner.counter);
            session.session_id = session_id.clone();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
            inner.current_params = Some(params.clone());
        }
        // The committed params are a CANDIDATE, not yet a rollback target: they
        // become known-good only once the run loop sees this session satisfy the
        // outcome gate (`known_good_tick`).
        self.known_good.lock().propose(params);

        self.publish(streaming_status(
            Some(active),
            active_profile,
            active_encode,
            preview_realized,
        ));
        for input in &degraded {
            if degraded_selected.as_deref() == Some(input.as_str()) {
                self.publish(capture_degraded_selected_notice(
                    input,
                    "no signal at start",
                ));
            } else {
                self.publish(capture_degraded_notice(input, "no signal at start"));
            }
        }

        Ok(StartResult {
            session_id,
            state: StreamState::Streaming,
        })
    }

    pub(crate) async fn stop_impl(
        &self,
        _params: Option<StopParams>,
    ) -> Result<StopResult, EngineError> {
        // Serialize against an in-flight start() for this whole call so we never
        // no-op on the transient Starting/session:None state and orphan the late
        // start's session (C2). Held until stop returns. A config change holds the
        // SAME mutex for its whole transaction, so a stop issued mid-change queues
        // behind it and resolves within the declared worst-case bound.
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_locked().await
    }

    /// The `stop` body, with the caller ALREADY holding `lifecycle` (see
    /// [`Self::start_locked`] for why the split exists).
    pub(crate) async fn stop_locked(&self) -> Result<StopResult, EngineError> {
        let was_streaming = {
            let mut inner = self.inner.lock();
            if inner.session.is_none() {
                return Ok(StopResult {
                    state: StreamState::Idle,
                });
            }
            inner.state = StreamState::Stopping;
            true
        };
        if was_streaming {
            self.publish(Event::status(StreamState::Stopping, false, None));
        }
        // Take the session OUT from under the lock before tearing it down:
        // teardown blocks on thread joins and a GStreamer NULL transition
        // (hundreds of ms on an SBC, unbounded if an element hangs), so it runs on
        // a spawn_blocking thread (C4) — the async worker stays free to answer
        // other RPCs and the watchdog ping keeps acquiring `inner` meanwhile.
        let session = {
            let mut inner = self.inner.lock();
            inner.current_params = None;
            inner.session.take()
        };
        self.known_good.lock().forget_candidate();
        // Signal the audio meter that the program is tearing down (→ Restoring)
        // BEFORE the device is released, then confirm the release AFTER teardown so
        // the idle sidecar only reacquires the ALSA handle once the program has let
        // it go (ADR-0007 acknowledged return handoff).
        if was_streaming {
            self.audio_meter_stream_stopping();
        }
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        if was_streaming {
            self.audio_meter_stream_released();
        }
        // Drop the now-dead program preview leg and leave session mode: the device
        // is released, so re-arm the idle preview pipeline if a consumer is still
        // connected (Todo 58). The desired-active flag survives the transition.
        self.preview_leg.leave_session();
        {
            let mut inner = self.inner.lock();
            inner.state = StreamState::Idle;
        }
        self.publish(Event::status(StreamState::Idle, false, None));
        Ok(StopResult {
            state: StreamState::Idle,
        })
    }

    /// Start the per-session control threads. The BUS watch (error propagation +
    /// EOS handling) always starts; the adaptive-bitrate thread starts ONLY for a
    /// transcode session — a passthrough graph has no encoder to drive, so the loop
    /// would have nothing to adapt and the plan splits the two startups apart.
    #[allow(
        clippy::expect_used,
        reason = "the wire BalancerAlgorithm enum maps exhaustively to supported runner algorithms"
    )]
    pub(crate) fn spawn_threads(&self, session: &mut Session, algo: BalancerAlgorithm) {
        if let Some(encoder) = session.encoder.clone() {
            let cfg = self.cfg.lock().clone();
            let bitrate_cfg = bitrate_config(&cfg, session.min_kbps, session.max_bps_kbps(), algo);
            let runner = BalancerRunner::new(
                &bitrate_cfg,
                None,
                cfg.srt.latency as i32,
                PAYLOAD_FULL as i32,
            )
            .expect("balancer algorithm is a known kind");

            let transport = Arc::clone(&session.transport);
            let unit = session.bitrate_unit;
            let property = session.bitrate_property;
            let max_bps = Arc::clone(&session.max_bps);
            let min_bps = kbps_to_bps_i32(session.min_kbps);
            let bus = self.bus.get().cloned();
            let origin = self.origin;
            let stop = Arc::clone(&session.bitrate_stop);
            session.bitrate_thread = Some(thread::spawn(move || {
                bitrate_loop(
                    transport,
                    move |kbps| set_encoder_bitrate(&encoder, property, unit, kbps),
                    runner,
                    max_bps,
                    min_bps,
                    bus,
                    origin,
                    stop,
                );
            }));
        }

        if let Some(gst_bus) = session.pipeline.bus() {
            let bus = self.bus.get().cloned();
            let levels = self.streaming_levels.clone();
            // The bus thread's only reach into engine state, and it degrades a leg
            // under the SAME lock the run-loop ticks take — so a bus-error degrade
            // and a hotplug degrade can never double-process one leg.
            let capture_errors = CaptureErrorRouter::new(Arc::clone(&self.inner));
            let stop = Arc::clone(&session.bus_stop);
            session.bus_thread = Some(thread::spawn(move || {
                bus_loop(gst_bus, bus, levels, capture_errors, stop);
            }));
        }

        if let Some(branch) = session.audio.clone() {
            let stop = Arc::clone(&session.audio_stop);
            session.audio_thread = Some(thread::spawn(move || {
                audio_actuator_loop(branch, stop);
            }));
        }

        // The ONE exclusive egress worker (ADR-0009 §7.2). Everything that touches
        // `transport.send`/`start`/`stop` for this session runs on it — live
        // egress, reconnect, and replay alike — because a single unpaced
        // `srt_send` was measured blocking ~2.0 s and that cannot sit on the
        // thread that pets `WatchdogSec`.
        let worker = EgressWorker {
            transport: Arc::clone(&session.transport),
            spool: session.spool.clone(),
            liveness: Arc::clone(&session.liveness),
            reconnect_request: Arc::clone(&session.reconnect_request),
            handles: session.egress.clone(),
            latency_ms: u32::try_from(session.transport_cfg.latency_ms).unwrap_or_default(),
            max_bitrate_bps: u64::try_from(session.max_bps.load(Ordering::Relaxed)).unwrap_or(0),
            payload_size: session.transport_cfg.effective_payload_size(),
            ctx: self.egress_ctx(),
        };
        session.egress_thread = Some(thread::spawn(move || egress_loop(worker)));
    }
}

/// The ALSA capture card this start will open, or `None` when it opens none
/// (silence, disabled, or network-embedded audio).
///
/// Resolved from the SAME [`resolve_audio_plan`] the builder uses, so the card the
/// meter reserves and the card the program later probes cannot diverge. `is_network`
/// is irrelevant here: it only ever chooses between two non-device plans, and every
/// one of those reserves nothing.
fn planned_alsa_device(params: &StartParams) -> Option<String> {
    let audio = params.audio.as_ref();
    match resolve_audio_plan(
        audio.and_then(|a| a.mode),
        audio.and_then(|a| a.device.as_deref()),
        false,
    ) {
        Ok(AudioPlan::Device { device }) => Some(device),
        _ => None,
    }
}
