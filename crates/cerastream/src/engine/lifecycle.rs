//! Stream start/stop lifecycle extracted from the session concern (E5, no
//! behavior change).
//!
//! Owns the `start`/`stop` bodies the facade's trait methods delegate to, plus
//! the per-session control-thread spawn. As a child module it reaches the
//! engine's private session state and the sibling concern helpers directly.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_bitrate::BalancerRunner;
use cerastream_core::graph::VideoCodec;
use cerastream_hal::{platform::Slot, Codec};
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    BalancerAlgorithm, StartParams, StartResult, StopResult, StreamState,
};
use cerastream_ipc::start_attempt::{StartAttemptId, StartConnection};
use cerastream_transport::PAYLOAD_FULL;

use super::audio::audio_actuator_loop;
use super::audio_meter::mode::meter_mode_for;
use super::capture_rebind::bus_error::CaptureErrorRouter;
use super::capture_resilience::StartOrigin;
use super::capture_resilience::{capture_degraded_notice, capture_degraded_selected_notice};
use super::egress::{egress_loop, EgressWorker};
use super::encode::{codec_str, set_encoder_bitrate, streaming_status};
use super::hardware::{platform_profile, resolve_video_codec};
use super::mic_routes::BoundAudio;
use super::pipeline::{bitrate_config, bitrate_loop, bus_loop};
use super::preview_leg::CaptureLeaseError;
use super::start_attempt::AttemptOwner;

use super::{teardown_off_worker, Engine, Inner, Session};

pub(super) fn preview_lease_error(error: CaptureLeaseError) -> EngineError {
    match error {
        CaptureLeaseError::PreviewEncoderBusy => EngineError::ParamsInvalid(
            "preview-encoder-busy: idle preview did not release the hardware encoder \
             within the bounded stream-start handoff"
                .to_string(),
        ),
    }
}

fn record_operator_start(inner: &mut Inner, params: &StartParams) {
    inner.intent.on_operator_start(params.clone());
    inner.failover_rate_policy = params.failover_rate_policy.unwrap_or_default();
    inner.rate_adapt_dwell = None;
    inner.rate_adapt_projection = None;
    inner.rate_adapt_origin = None;
    inner.rate_adapt_restore_pending = false;
}

impl Inner {
    pub(super) fn start_fenced(&self) -> bool {
        self.session.is_some() || self.retiring.is_some() || self.state != StreamState::Idle
    }

    fn check_vacant(&self) -> Result<(), EngineError> {
        if self.start_fenced() {
            return Err(EngineError::AlreadyStreaming);
        }
        Ok(())
    }
}

fn start_degradation_reason(cause: Option<CaptureCause>) -> &'static str {
    match cause {
        Some(CaptureCause::UnsupportedFormat) => "unsupported-format at start",
        Some(CaptureCause::InterlacedUnsupported) => "interlaced-unsupported at start",
        Some(CaptureCause::SourceChanged) => "source-changed at start",
        Some(CaptureCause::NegotiationFailed) => "negotiation_failed at start",
        Some(CaptureCause::NoSignal) | None => "no signal at start",
        Some(CaptureCause::DeviceBusy) => "device_busy at start",
        Some(CaptureCause::NoSiliconConverter) => "no_silicon_converter at start",
        Some(CaptureCause::DecoderUnavailable) => "decoder-unavailable at start",
        Some(CaptureCause::SoftwarePixelPathRejected) => "software-pixel-path-rejected at start",
        Some(CaptureCause::CompositionUnsupported) => "composition-unsupported at start",
        Some(CaptureCause::SecondaryUnavailable) => "secondary-unavailable at start",
    }
}

async fn play_graph(
    pipeline: gst::Pipeline,
    verified: Option<Arc<super::mic_routes::CaptureRelease>>,
    cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
) -> Result<(), EngineError> {
    tokio::task::spawn_blocking(move || {
        let Some(verified) = verified else {
            return super::play_state::start(
                &pipeline,
                gst::ClockTime::from_seconds(5),
                cancel.as_deref(),
            );
        };
        verified.retain(&pipeline);
        verified
            .transition(&pipeline, Duration::from_secs(5), move |pipeline| {
                let pipeline = pipeline.downcast_ref::<gst::Pipeline>().ok_or_else(|| {
                    EngineError::Internal("verified program is not a pipeline".into())
                })?;
                super::play_state::start(
                    pipeline,
                    gst::ClockTime::from_seconds(5),
                    cancel.as_deref(),
                )
            })
            .unwrap_or_else(|| Err(super::mic_routes::unavailable()))
    })
    .await
    .map_err(|error| EngineError::Internal(format!("play task failed: {error}")))?
}

// Preserve the legacy partial-Start unwind. Scoped graphs use retained release.
async fn unwind_legacy_start(inner: &parking_lot::Mutex<Inner>, session: &mut Session) {
    inner.lock().assembling = None;
    let pipeline = session.pipeline.clone();
    let transport = Arc::clone(&session.transport);
    let router = session.allocation_router.take();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(router) = router {
            router.close();
        }
        let _ = pipeline.set_state(gst::State::Null);
        transport.stop();
    })
    .await;
}

impl Engine {
    pub(crate) async fn start_impl(&self, params: StartParams) -> Result<StartResult, EngineError> {
        // Serialize against stop()/shutdown() for this whole call so neither the
        // build nor the offloaded connect/play can interleave with a teardown
        // (C2/C4). Held until start returns; legal across the spawn_blocking awaits
        // below because it is a tokio (not std) guard.
        let _lifecycle = self.lifecycle.lock().await;
        self.lifecycle_jobs.check_open()?;
        {
            let mut inner = self.inner.lock();
            if inner.session.is_none()
                && inner.retiring.is_none()
                && inner.state == StreamState::Idle
            {
                record_operator_start(&mut inner, &params);
            }
        }
        self.validate_start_config(&params, StartOrigin::Operator, None)?;
        let created = self
            .lifecycle_jobs
            .while_open(|| self.claim_start(&params, StartOrigin::Operator))?;
        self.launch_graph(params, StartOrigin::Operator, None, None, created)
            .await
    }

    pub(super) async fn start_attempt_impl(
        &self,
        params: StartParams,
        id: StartAttemptId,
        connection: StartConnection,
        proofs: Option<Vec<String>>,
    ) -> Result<StartResult, EngineError> {
        self.inner.lock().reservations.check(&id, connection)?;
        let _lifecycle = self.lifecycle.lock().await;
        self.lifecycle_jobs.check_open()?;
        self.inner.lock().reservations.check(&id, connection)?;
        #[cfg(test)]
        {
            let barrier = self.start_validation_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("validation observer");
                resume.await.expect("resume validation");
            }
        }
        let binding = match proofs {
            Some(proofs) => self.bind_mic_start(&params, proofs).await,
            None => Ok(None),
        };
        // Report validation errors before checking ownership again at claim.
        let binding = match binding.and_then(|binding| {
            self.validate_start_config(&params, StartOrigin::Operator, binding.as_deref())?;
            self.validate_start_encoder(&params)?;
            Ok(binding)
        }) {
            Ok(binding) => binding,
            Err(error) => {
                self.inner.lock().reservations.consume(&id);
                return Err(error);
            }
        };
        let owner = self.lifecycle_jobs.while_open(|| {
            let mut inner = self.inner.lock();
            inner.reservations.check(&id, connection)?;
            inner.reservations.consume(&id);
            inner.check_vacant()?;
            let owner = AttemptOwner::new(id, connection);
            inner.attempt_owner = Some(Arc::clone(&owner));
            inner.operator_stop_id = None;
            *self.known_good.lock() = Default::default();
            inner.last_release_deadline = None;
            self.preview_leg.capture_geometry().forget_undo();
            // A new identity clears the previous stream's end.
            inner.last_end = None;
            inner.state = StreamState::Starting;
            self.publish_lifecycle(
                &inner,
                Event::status(StreamState::Starting, false, None).with_attempt(inner.attempt_id()),
            );
            Ok(owner)
        })?;
        self.launch_graph(params, StartOrigin::Operator, Some(owner), binding, false)
            .await
    }

    /// The `start` body, with the caller ALREADY holding `lifecycle`. Split out so
    /// the config-change transaction can rebuild a session through the same proven
    /// path (device handoff → connect → PLAYING → threads) without re-entering the
    /// mutex it is itself holding. Behaviour is byte-identical to the old inline body.
    pub(super) async fn start_locked(
        &self,
        params: StartParams,
        origin: StartOrigin,
        binding: Option<Arc<BoundAudio>>,
    ) -> Result<StartResult, EngineError> {
        self.validate_start_config(&params, origin, binding.as_deref())?;
        let created = self.claim_start(&params, origin)?;
        self.launch_graph(params, origin, None, binding, created)
            .await
    }

    /// Returns whether this claim created a legacy identity: an operator Start with
    /// no owner and no identity yet. A rebuild keeps the identity it already has.
    fn claim_start(&self, params: &StartParams, origin: StartOrigin) -> Result<bool, EngineError> {
        let mut inner = self.inner.lock();
        inner.check_vacant()?;
        self.validate_start_encoder(params)?;
        let created = origin == StartOrigin::Operator
            && inner.attempt_owner.is_none()
            && inner.legacy_stream.is_none();
        if created {
            inner.legacy_stream = Some(super::start_attempt::LegacyStream::new()?);
            inner.operator_stop_id = None;
            *self.known_good.lock() = Default::default();
            inner.last_release_deadline = None;
            self.preview_leg.capture_geometry().forget_undo();
            inner.last_end = None;
        }
        inner.state = StreamState::Starting;
        if origin == StartOrigin::Operator {
            self.publish_lifecycle(
                &inner,
                Event::status(StreamState::Starting, false, None).with_attempt(inner.attempt_id()),
            );
        }
        Ok(created)
    }

    fn validate_start_config(
        &self,
        params: &StartParams,
        origin: StartOrigin,
        binding: Option<&BoundAudio>,
    ) -> Result<(), EngineError> {
        let is_network = super::capture::capture_intent_from_pipeline(&params.pipeline)
            .is_ok_and(|intent| super::capture::network_leg(intent).is_some());
        super::audio_mix::validate(params.audio.as_ref(), is_network)?;
        super::audio_mix::validate_devices(
            params.audio.as_ref(),
            &self.device_registry_guard(),
            origin,
            &|key| {
                binding.map_or_else(
                    || super::audio::can_reprobe(key),
                    |routes| routes.contains(key),
                )
            },
        )?;
        if let Some(composition) = &params.composition {
            super::composition::validate_geometry_support(composition)?;
        }
        Ok(())
    }

    fn validate_start_encoder(&self, params: &StartParams) -> Result<(), EngineError> {
        let codec = match resolve_video_codec(params.codec, platform_profile(self.platform))? {
            VideoCodec::H264 | VideoCodec::X264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        self.plan.provider(Slot::Encode(codec)).map_err(|_| {
            EngineError::ParamsInvalid(format!(
                "codec-unsupported: codec '{}' is not available on platform '{}'",
                codec_str(codec),
                self.platform.as_str()
            ))
        })?;
        Ok(())
    }

    async fn launch_graph(
        &self,
        params: StartParams,
        origin: StartOrigin,
        initial: Option<Arc<AttemptOwner>>,
        binding: Option<Arc<BoundAudio>>,
        created_legacy: bool,
    ) -> Result<StartResult, EngineError> {
        let attempt_id = self.inner.lock().attempt_id();
        let rebuilding = initial.is_none() && !created_legacy;
        let cancel = Some(self.claim_graph_admission()?);
        let cancelled = || {
            initial
                .as_ref()
                .is_some_and(|owner| owner.cancelled.load(Ordering::Acquire))
                || cancel.as_ref().is_some_and(|token| token.check().is_err())
        };
        let algo = params.bitrate.balancer;
        let fail_idle = |engine: &Self, err: EngineError| {
            {
                let mut inner = engine.inner.lock();
                if inner.operator_stop_matched() {
                    engine.leave_to_operator_stop(&mut inner);
                    return EngineError::StartCancelled;
                }
                inner.assembling = None;
                inner.rebuild_cancel = None;
                inner.state = StreamState::Idle;
            }
            if rebuilding {
                // Terminal retirement or the replacement launch owns handback.
                return err;
            }
            // Re-arm the idle preview (leave_session rebuilds it if a consumer is still
            // connected) on every start-failure path, mirroring the stop teardown. Here
            // too nothing verified that a failed graph released its devices.
            engine.preview_leg.leave_session();
            // Return the audio-meter sidecar to the device on every post-handoff
            // failure (a no-op/fenced when the handoff never advanced past idle).
            engine.audio_meter_confirm_stream(false);
            let mut inner = if origin == StartOrigin::Operator {
                engine.restore_until_stable("after failed start")
            } else {
                engine.inner.lock()
            };
            if initial.is_some() {
                inner.finish_attempt();
            }
            // A launch whose claim created the legacy identity ends it on every error.
            if created_legacy {
                inner.finish_legacy();
            }
            if origin == StartOrigin::Operator && (attempt_id.is_none() || initial.is_some()) {
                engine.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
            }
            err
        };
        if cancelled() {
            return Err(fail_idle(self, EngineError::StartCancelled));
        }
        // Release the capture device from any idle-preview pipeline BEFORE the
        // program graph opens it (Todo 58 device handoff). A bounded NULL join: if
        // the idle pipeline does not release the device in time we fail the start
        // closed rather than racing into a probable V4L2 EBUSY (Todo 10 items 2+6).
        // Symmetric with the leave_session on stop/shutdown/failure.
        if let Err(error) = self.preview_leg.enter_session() {
            return Err(fail_idle(self, preview_lease_error(error)));
        }
        if cancelled() {
            return Err(fail_idle(self, EngineError::StartCancelled));
        }
        let bound = binding.as_ref().and_then(|plan| plan.backend());
        let audio_backend = match self
            .prepare_audio_backend(params.audio.as_ref(), bound)
            .await
        {
            Ok(backend) => backend,
            Err(error) => return Err(fail_idle(self, error)),
        };
        if cancelled() {
            return Err(fail_idle(self, EngineError::StartCancelled));
        }
        #[cfg(test)]
        {
            let barrier = self.start_meter_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("meter handoff observer");
                resume.await.expect("resume meter handoff");
            }
        }
        if cancelled() {
            return Err(fail_idle(self, EngineError::StartCancelled));
        }
        // Before the program opens its cards, every meter capture that cannot share them
        // is released and barred (ADR-0007 §14); a PipeWire capture keeps running beside a
        // PipeWire program (ADR-0010). The meter is told the program's own backend: a
        // `reload-config` may have moved the meter to another since it was fixed above.
        let meter_mode = meter_mode_for(&params);
        if let Err(code) = self.audio_meter_begin_stream(&meter_mode, audio_backend) {
            return Err(fail_idle(self, EngineError::Internal(code.to_string())));
        }
        if cancelled() {
            return Err(fail_idle(self, EngineError::StartCancelled));
        }
        // Start the graph's budget before video preflight, not at its first
        // audio open. Candidate and rollback each reach this same boundary.
        let capture = binding.as_ref().map(|plan| {
            plan.for_graph(
                std::time::Instant::now() + self.change_deadlines.lock().build(),
                cancel.clone(),
            )
        });
        let release = capture.as_ref().and_then(|plan| plan.capture_owner());
        let build = || {
            self.make_session(
                &params,
                audio_backend,
                origin,
                capture,
                super::audio::AudioSafety {
                    cancel: cancel.clone(),
                    kept: Some(Arc::clone(&self.kept_capture)),
                },
            )
        };
        let result = if rebuilding
            && tokio::runtime::Handle::current().runtime_flavor()
                == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(build)
        } else {
            build()
        };
        let mut session = match result {
            Ok(s) => s,
            Err(error) => {
                if let Some(release) = release.or_else(|| {
                    (!self.kept_capture.can_open()).then(|| Arc::clone(&self.kept_capture))
                }) {
                    self.retire_failed_capture(release, origin, initial.is_some());
                    return Err(error);
                }
                return Err(fail_idle(self, error));
            }
        };
        if let Some(token) = &cancel {
            session.egress.reconnect_cancel = Arc::clone(token);
        }
        if release.as_ref().is_some_and(|owner| !owner.finish_build()) {
            self.retire_failed_start(session, initial.is_some());
            return Err(super::mic_routes::unavailable());
        }
        if cancelled() {
            self.retire_failed_start(session, initial.is_some());
            return Err(EngineError::StartCancelled);
        }

        // Offload the transport connect off the async worker: the SRT/SRTLA
        // handshake can block for seconds on a flaky link, and every other IPC
        // call (and the watchdog ping) must stay answerable meanwhile. The
        // unconnected transport was made in build_session; we connect it here.
        if let Err(e) = self
            .connect_graph(
                &params,
                Arc::clone(&session.transport),
                cancel.clone().filter(|_| rebuilding),
            )
            .await
        {
            if rebuilding || attempt_id.is_some() || session.mic_release.is_some() {
                self.retire_failed_start(session, initial.is_some());
                return Err(e);
            }
            return Err(fail_idle(self, e));
        }
        if cancelled() {
            self.retire_failed_start(session, initial.is_some());
            return Err(EngineError::StartCancelled);
        }

        // Offload the PLAYING transition + its up-to-5 s state wait the same way.
        if let Err(e) = play_graph(
            session.pipeline.clone(),
            session.mic_release.clone(),
            cancel.clone(),
        )
        .await
        {
            if rebuilding || attempt_id.is_some() || session.mic_release.is_some() {
                self.retire_failed_start(session, initial.is_some());
                return Err(e);
            }
            unwind_legacy_start(&self.inner, &mut session).await;
            return Err(fail_idle(self, e));
        }
        if cancelled() {
            self.retire_failed_start(session, initial.is_some());
            return Err(EngineError::StartCancelled);
        }

        // The program is now PLAYING. `fallbackswitch` overwrites its active sink
        // pad with its FIRST sink pad on every `Ready -> Paused` transition, so the
        // `active-pad` the graph was assembled with (written while the element was
        // still NULL/READY) is discarded the moment the pipeline goes to PLAYING.
        // Re-assert the resolved start-time leg here, or a start whose chosen leg is
        // not the first spliced capture device silently streams that first device
        // (an explicit `start.input_id` on the HDMI-RX rendered the USB camera)
        // while status still reports the requested input.
        if let Err(error) = session.reassert_active_pad() {
            if attempt_id.is_some() || session.mic_release.is_some() {
                self.retire_failed_start(session, initial.is_some());
                return Err(error);
            }
            unwind_legacy_start(&self.inner, &mut session).await;
            return Err(fail_idle(self, error));
        }

        if let Some(audit) = session.pixel_audit.as_ref() {
            if let Err(error) = audit.violation() {
                if attempt_id.is_some() || session.mic_release.is_some() {
                    self.retire_failed_start(session, initial.is_some());
                    return Err(EngineError::ParamsInvalid(error.to_string()));
                }
                unwind_legacy_start(&self.inner, &mut session).await;
                return Err(fail_idle(
                    self,
                    EngineError::ParamsInvalid(error.to_string()),
                ));
            }
        }

        // The program reached PLAYING. ALSA confirms its ownership handoff;
        // PipeWire selects program-tail reporting while its sidecar stays open.
        // Both name the program target so streaming levels are attributed correctly.
        self.audio_meter_set_streaming_device(
            session
                .audio
                .as_ref()
                .map(|branch| branch.lock().device().to_string())
                .or_else(|| {
                    session
                        .audio_mix
                        .as_ref()
                        .and(meter_mode.alsa_device())
                        .map(str::to_string)
                }),
        );
        self.audio_meter_confirm_stream(true);

        // A signal-less leg degraded at start: the stream reached PLAYING on the
        // remaining legs, so surface each dropped input as a non-fatal notice
        // (degraded, not dead) once the streaming status is out.
        let degraded = session.degraded_inputs.clone();
        let degraded_selected = session
            .rebind
            .as_ref()
            .and_then(|c| c.degraded_selected.clone());
        let capture_causes = session
            .rebind
            .as_ref()
            .map(|context| context.capture_causes.clone())
            .unwrap_or_default();
        #[cfg(test)]
        {
            let barrier = self.start_commit_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("commit observer");
                resume.await.expect("resume commit");
            }
        }
        let session_id;
        let session_audio;
        {
            let mut inner = self.inner.lock();
            if cancelled() {
                drop(inner);
                self.retire_failed_start(session, initial.is_some());
                return Err(EngineError::StartCancelled);
            }
            if initial.is_some() {
                record_operator_start(&mut inner, &params);
                inner.intent.bound_audio.clone_from(&binding);
            }
            if origin == StartOrigin::Internal {
                super::rate_adapt::preserve_intended_route(&inner, &mut session);
            }
            session.failover_rate_policy = inner.failover_rate_policy;
            inner.counter += 1;
            if initial.is_some() || created_legacy {
                inner.settled_encode_generation = inner.counter;
            }
            session_id = format!("cs-{}", inner.counter);
            session.session_id = session_id.clone();
            session.launch.seq = inner.counter;
            session_audio = session.audio_report();
            let status = streaming_status(
                Some(session.active.clone()),
                session.active_profile.clone(),
                session.active_encode(),
                session.preview_encoder_realized(),
                session_audio.clone(),
            )
            .with_attempt(attempt_id);
            self.spawn_threads(&mut session, algo);
            inner.assembling = None;
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
            inner.current_params = Some(params.clone());
            if let Some(owner) = initial.as_ref() {
                owner.committed.store(true, Ordering::Relaxed);
                owner.mark_committed();
            }
            if let Some(legacy) = inner.legacy_stream.as_mut() {
                legacy.mark_committed();
            }
            inner.rebuild_cancel = None;
            self.publish_lifecycle(&inner, status);
        }
        // The committed params are a CANDIDATE, not yet a rollback target: they
        // become known-good only once the run loop sees this session satisfy the
        // outcome gate (`known_good_tick`).
        if origin == StartOrigin::Operator {
            let input_identity = self.capture_input_identity(&params);
            let mut known_good = self.known_good.lock();
            if let Some(binding) = binding {
                known_good.propose_target(super::change_policy::KnownGoodTarget {
                    params,
                    input_identity,
                    bound_audio: Some(binding),
                });
            } else {
                known_good.propose(params, input_identity);
            }
        }

        for input in &degraded {
            let capture_cause = capture_causes.get(input).copied();
            let why = start_degradation_reason(capture_cause);
            if degraded_selected.as_deref() == Some(input.as_str()) {
                self.publish(capture_degraded_selected_notice(input, why, capture_cause));
            } else {
                self.publish(capture_degraded_notice(input, why, capture_cause));
            }
        }

        Ok(StartResult {
            session_id,
            state: StreamState::Streaming,
            session_audio,
        })
    }

    async fn connect_graph(
        &self,
        params: &StartParams,
        transport: Arc<dyn cerastream_transport::Transport>,
        cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    ) -> Result<(), EngineError> {
        let tcfg = self.transport_config(params);
        tokio::task::spawn_blocking(move || match cancel.as_deref() {
            Some(cancel) => transport.start_cancellable(&tcfg, cancel),
            None => transport.start(&tcfg),
        })
        .await
        .map_err(|error| EngineError::Internal(format!("connect task failed: {error}")))?
        .map_err(|error| EngineError::Internal(format!("transport connect: {error}")))
    }
    pub(super) async fn stop_untargeted(&self) -> Result<StopResult, EngineError> {
        let target = {
            #[cfg(test)]
            let witness = self.stop_lock_entry_for_test();
            let mut inner = self.inner.lock();
            #[cfg(test)]
            if let Some(witness) = witness {
                witness.report(self, &inner);
            }
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            inner.cancel_capture_transition();
            let target = inner.current_stream().map(|(id, _)| id);
            inner.record_untargeted_stop();
            self.publish_authority(&inner);
            target
        };
        // Serialize against an in-flight start() for this whole call so we never
        // no-op on the transient Starting/session:None state and orphan the late
        // start's session (C2). Held until stop returns. A config change holds the
        // SAME mutex for its whole transaction, so a stop issued mid-change queues
        // behind it and resolves within the declared worst-case bound.
        let _lifecycle = self.lifecycle.lock().await;
        let (owner, active) = {
            // Name the stream this Stop actually ends: one may have claimed the
            // engine while it waited. The first recorded cause still wins.
            let mut inner = self.inner.lock();
            if target
                .as_ref()
                .is_some_and(|id| !inner.is_current_stream(id))
            {
                return Ok(StopResult {
                    state: inner.state,
                    attempt_id: None,
                    outcome: None,
                });
            }
            inner.record_untargeted_stop();
            self.publish_authority(&inner);
            match inner.attempt_owner.as_ref() {
                Some(owner) => (Some(Arc::clone(owner)), true),
                None => (
                    inner
                        .retiring
                        .as_ref()
                        .and_then(|r| r.attempt_owner())
                        .cloned(),
                    false,
                ),
            }
        };
        if let Some(owner) = owner {
            if active {
                self.retire_scoped_stream();
            }
            self.settle_scoped_stop(&owner, active).await?;
            return Ok(StopResult::idle());
        }
        self.stop_locked().await
    }

    fn retire_failed_start(&self, session: Session, finish: bool) {
        self.audio_meter_stream_stopping();
        let mut inner = self.inner.lock();
        inner.state = StreamState::Idle;
        self.install_retirement(&mut inner, session, finish);
        if finish {
            inner.finish_attempt();
            self.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
        }
    }

    fn retire_failed_capture(
        &self,
        release: Arc<super::mic_routes::CaptureRelease>,
        origin: StartOrigin,
        finish: bool,
    ) {
        self.audio_meter_stream_stopping();
        let mut inner = self.inner.lock();
        inner.state = StreamState::Idle;
        let terminal = origin == StartOrigin::Operator && !inner.change_in_flight;
        self.install_capture_retirement(&mut inner, release, terminal);
        if finish {
            inner.finish_attempt();
            self.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
        }
    }

    /// Called with lifecycle held, after comparing the logical owner for scoped Cancel.
    pub(super) fn retire_scoped_stream(&self) {
        self.retire_current_stream(false);
    }

    /// Only shutdown's own retirement (not an accepted job or retained end)
    /// may mark the exact no-cause owner for omission from restart history.
    pub(super) fn retire_current_stream(&self, shutdown: bool) {
        let had_session = {
            let mut inner = self.inner.lock();
            inner.intent.clear_transaction();
            inner.intent.projection_diverged = false;
            if inner.session.is_some() {
                inner.state = StreamState::Stopping;
                self.publish_lifecycle(
                    &inner,
                    Event::status(StreamState::Stopping, false, None)
                        .with_attempt(inner.attempt_id()),
                );
            }
            inner.session.is_some()
        };
        if had_session {
            self.audio_meter_stream_stopping();
        }
        {
            let mut inner = self.inner.lock();
            if shutdown {
                if let Some(owner) = inner
                    .attempt_owner
                    .as_ref()
                    .filter(|owner| owner.cause().is_none())
                {
                    if let Some(bus) = self.bus.get() {
                        bus.suppress_shutdown_end(owner.id.clone());
                    }
                }
            }
            inner.current_params = None;
            if let Some(session) = inner.session.take() {
                self.install_retirement(&mut inner, session, true);
            } else if inner.operator_stop_matched() {
                self.leave_to_operator_stop(&mut inner);
            }
            let state = if inner.retiring.is_some() {
                StreamState::Stopping
            } else {
                StreamState::Idle
            };
            inner.state = state;
            inner.finish_attempt();
            if state == StreamState::Idle {
                self.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
            } else {
                self.publish_authority(&inner);
            }
        }
        self.known_good.lock().forget_candidate();
    }

    /// The `stop` body, with the caller ALREADY holding `lifecycle` (see
    /// [`Self::start_locked`] for why the split exists).
    pub(crate) async fn stop_locked(&self) -> Result<StopResult, EngineError> {
        let (legacy, guarded) = {
            let inner = self.inner.lock();
            (
                inner
                    .legacy_stream
                    .as_ref()
                    .map(|legacy| legacy.id.clone())
                    .or_else(|| {
                        inner
                            .retiring
                            .as_ref()
                            .and_then(|slot| slot.retained_legacy_id().cloned())
                    }),
                inner
                    .session
                    .as_ref()
                    .is_some_and(|s| s.mic_release.is_some()),
            )
        };
        if let Some(target) = legacy {
            self.retire_scoped_stream();
            return self.settle_legacy_stop(target).await;
        }
        if guarded {
            self.retire_scoped_stream();
            let deadline = self.change_deadlines.lock().teardown();
            self.teardown_bounded(deadline).await.map_err(|_| {
                EngineError::Internal("verified microphone release unconfirmed".into())
            })?;
            return Ok(StopResult::idle());
        }
        {
            let mut inner = self.inner.lock();
            if inner.session.is_none() {
                inner.finish_legacy();
                self.publish_authority(&inner);
                return Ok(StopResult::idle());
            }
            inner.state = StreamState::Stopping;
            self.publish_lifecycle(&inner, Event::status(StreamState::Stopping, false, None));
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
        // ALSA enters Restoring before teardown and reacquires once teardown has run,
        // whether or not the pipeline reached NULL; PipeWire only clears concurrent
        // program-tail reporting. The coordinator owns that distinction on both calls.
        self.audio_meter_stream_stopping();
        if let Some(session) = session {
            teardown_off_worker(session).await;
        }
        self.audio_meter_stream_released();
        // Drop the now-dead program preview leg and leave session mode: the teardown
        // has run, so re-arm the idle preview pipeline if a consumer is still
        // connected (Todo 58). The desired-active flag survives the transition. It
        // runs before the restore so no native work follows the final comparison.
        self.preview_leg.leave_session();
        let mut inner = self.restore_until_stable("after stop");
        inner.state = StreamState::Idle;
        inner.finish_legacy();
        self.publish_lifecycle(&inner, Event::status(StreamState::Idle, false, None));
        Ok(StopResult::idle())
    }

    /// Restore the saved audio backend without `inner` (the restore takes the
    /// monitor, registry and meter locks), then confirm it under `inner`; a preference saved meanwhile (a `next_only` reload) is
    /// restored too. The caller ends the stream under the returned guard, so a
    /// later save finds no identity.
    fn restore_until_stable(&self, context: &str) -> parking_lot::MutexGuard<'_, Inner> {
        let mut restored = self.cfg.lock().audio.backend;
        loop {
            if let Err(error) = self.apply_audio_backend(restored) {
                cerastream_core::jlog!(Error, "audio backend restore {context}: {error}");
            }
            #[cfg(test)]
            self.restore_pass_for_test();
            let inner = self.inner.lock();
            let current = self.cfg.lock().audio.backend;
            if current == restored {
                return inner;
            }
            drop(inner);
            restored = current;
        }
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
            let live = session.bounds.get();
            let bitrate_cfg = bitrate_config(&cfg, live.min_kbps, live.max_kbps, algo);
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
            let bounds = Arc::clone(&session.bounds);
            let bus = self.bus.get().cloned();
            let origin = self.origin;
            let stop = Arc::clone(&session.bitrate_stop);
            session.bitrate_thread = Some(thread::spawn(move || {
                bitrate_loop(
                    transport,
                    move |kbps| set_encoder_bitrate(&encoder, property, unit, kbps),
                    runner,
                    bounds,
                    bus,
                    origin,
                    stop,
                );
            }));
        }

        if let Some(gst_bus) = session.pipeline.bus() {
            let bus = self.bus.get().cloned();
            let levels = self.streaming_levels.clone();
            levels.configure(Some(session));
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
            let registry = self.device_registry();
            session.audio_thread = Some(thread::spawn(move || {
                audio_actuator_loop(branch, registry, stop);
            }));
        }
        if let Some(mix) = session.audio_mix.clone() {
            let stop = Arc::clone(&session.audio_stop);
            let registry = self.device_registry();
            session.audio_thread = Some(thread::spawn(move || {
                super::audio_mix::mix_actuator_loop(mix, registry, stop);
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
            max_bitrate_bps: u64::try_from(session.bounds.get().max_bps_i32()).unwrap_or(0),
            payload_size: session.transport_cfg.effective_payload_size(),
            ctx: self.egress_ctx(),
        };
        session.egress_thread = Some(thread::spawn(move || egress_loop(worker)));
    }
}

/// Test seam: Stop signals its lock entry, then reports the saved backend and
/// the live bitrate ceiling it found once it held `inner`, before any change.
#[cfg(test)]
pub(super) struct StopLockWitness {
    pub(super) entering: std::sync::mpsc::Sender<()>,
    pub(super) found: std::sync::mpsc::Sender<(cerastream_core::config::AudioBackend, Option<u32>)>,
}

#[cfg(test)]
impl StopLockWitness {
    fn report(self, engine: &Engine, inner: &Inner) {
        let ceiling = inner.session.as_ref().map(|s| s.bounds.get().max_kbps);
        let backend = engine.cfg.lock().audio.backend;
        self.found.send((backend, ceiling)).expect("stop witness");
    }
}

#[cfg(test)]
impl Engine {
    /// Count one one-shot restore pass.
    fn restore_pass_for_test(&self) {
        self.restore_passes.fetch_add(1, Ordering::SeqCst);
    }

    /// Signal an armed witness that this Stop is about to take `inner`.
    fn stop_lock_entry_for_test(&self) -> Option<StopLockWitness> {
        let witness = self.stop_lock_witness.lock().take()?;
        witness.entering.send(()).expect("stop witness");
        Some(witness)
    }

    /// Publish `frames` lifecycle frames of the current state, as fast as possible.
    pub(crate) fn flood_lifecycle_for_test(&self, frames: usize) {
        let inner = self.inner.lock();
        for _ in 0..frames {
            self.publish_lifecycle(
                &inner,
                Event::status(inner.state, inner.state == StreamState::Streaming, None),
            );
        }
    }
}
