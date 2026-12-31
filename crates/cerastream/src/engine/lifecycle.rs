//! Stream start/stop lifecycle extracted from the session concern (E5, no
//! behavior change).
//!
//! Owns the `start`/`stop` bodies the facade's trait methods delegate to, plus
//! the per-session control-thread spawn. As a child module it reaches the
//! engine's private session state and the sibling concern helpers directly.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_bitrate::BalancerRunner;
use cerastream_core::config::RelayProtocol;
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
use super::authority::CutIn;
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

use super::{Engine, Inner, Session};

mod failed_launch;
mod handoff;
pub(super) use handoff::Pick;
mod projection;
mod stream_exit;

pub(super) use projection::{LiveProof, Proofs, Step};
pub(super) use stream_exit::RetireFor;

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
    inner.rate_adapt_restore_pending = false;
}

impl Inner {
    pub(super) fn start_fenced(&self) -> bool {
        self.session.is_some() || self.retiring.is_some() || self.state != StreamState::Idle
    }

    /// S1: a fresh Start needs no graph, fence or identity: a current identity
    /// always fences it, a retained one fences it through its slot, and a pending
    /// end is finished first by every admission.
    fn check_vacant(&self) -> Result<(), EngineError> {
        if self.start_fenced()
            || self.current_record().is_some()
            || self.stop_ledger.pending.is_some()
        {
            return Err(EngineError::AlreadyStreaming);
        }
        Ok(())
    }
}

/// What a launch owns and which Stop cuts into it, fixed when it is claimed and
/// carried to `launch_graph`. A fresh Start owns the identity it creates and
/// ends it on failure; a transaction's rebuild (an Apply's or a capture
/// recovery's) re-uses the transaction's identity, never creates one, and
/// leaves its end to the transaction (rollback, terminal Idle or the cut-in).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Launch {
    Fresh,
    Apply,
    Recovery,
}

impl Launch {
    pub(super) fn owns_identity(self) -> bool {
        self == Self::Fresh
    }

    pub(super) fn cut_in(self) -> CutIn {
        match self {
            Self::Fresh => CutIn::Launch,
            Self::Apply => CutIn::Apply,
            Self::Recovery => CutIn::Camera,
        }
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

fn start_notices(session: &Session) -> Vec<Event> {
    let context = session.rebind.as_ref();
    let selected = context.and_then(|ctx| ctx.degraded_selected.as_deref());
    let lost = session.cameras.lost().into_iter();
    lost.map(|id| {
        let cause = context.and_then(|ctx| ctx.capture_causes.get(&id).copied());
        let why = start_degradation_reason(cause);
        if selected == Some(id.as_str()) {
            capture_degraded_selected_notice(&id, why, cause)
        } else {
            capture_degraded_notice(&id, why, cause)
        }
    })
    .collect()
}

/// One native step of `pipeline` off the async worker, run by the owner of its
/// verified microphones when it has them. Returns when the graph must be playing.
async fn graph_step(
    pipeline: gst::Pipeline,
    verified: Option<Arc<super::mic_routes::CaptureRelease>>,
    until: Option<Instant>,
    step: impl FnOnce(&gst::Element) -> Result<(), EngineError> + Send + 'static,
) -> Result<Instant, EngineError> {
    tokio::task::spawn_blocking(move || {
        let Some(verified) = verified else {
            if until.is_some_and(|end| Instant::now() >= end) {
                return Err(EngineError::StartCancelled);
            }
            step(pipeline.upcast_ref())?;
            let due = Instant::now() + Duration::from_secs(5);
            return Ok(until.map_or(due, |end| end.min(due)));
        };
        let due = verified.deadline(Duration::from_secs(5));
        let due = until.map_or(due, |end| end.min(due));
        #[cfg(test)]
        verified.timing.note("begin graph step");
        verified
            .transition_until(&pipeline, due, step)
            .unwrap_or_else(|| {
                #[cfg(test)]
                verified.timing.note("graph step missing receipt");
                Err(super::mic_routes::unavailable())
            })?;
        Ok(due)
    })
    .await
    .map_err(|error| EngineError::Internal(format!("play task failed: {error}")))?
}

/// A path names whichever camera has the node now, an open file only one. Opening those
/// cameras first lets the launch's last check judge what the program will read.
async fn open_node_cameras(
    graph: Arc<super::launch_watch::Watch>,
    pipeline: gst::Pipeline,
    verified: Option<Arc<super::mic_routes::CaptureRelease>>,
    until: Option<Instant>,
) -> Result<(), EngineError> {
    if graph.nodes.lock().is_empty() {
        return Ok(());
    }
    let open = move |_: &gst::Element| {
        super::play_state::open_nodes(&graph);
        Ok(())
    };
    graph_step(pipeline, verified, until, open).await.map(drop)
}

impl Session {
    async fn arm_and_play(
        &mut self,
        strict: bool,
        until: Option<Instant>,
        cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    ) -> Result<Instant, EngineError> {
        let selection = self.arm_picture(strict);
        self.launch_stage(
            "armed",
            if selection.is_ok() { "ok" } else { "failed" },
            until,
        );
        let selection = selection?;
        self.egress.timeline.install(&self.pipeline)?;
        #[cfg(test)]
        super::config_change_tests::kept_link::delivery::observe(self);
        if let Some(verified) = &self.mic_release {
            verified.retain(&self.pipeline);
        }
        let due = graph_step(
            self.pipeline.clone(),
            self.mic_release.clone(),
            until,
            move |pipeline| super::play_state::request(pipeline, selection, cancel.as_deref()),
        )
        .await;
        self.launch_stage(
            "play_requested",
            if due.is_ok() { "ok" } else { "failed" },
            due.as_ref().ok().copied(),
        );
        due
    }
}

impl Engine {
    pub(crate) async fn start_impl(
        &self,
        mut params: StartParams,
    ) -> Result<StartResult, EngineError> {
        let requested = Instant::now();
        // Serialize against stop()/shutdown() from custody on so neither the
        // build nor the offloaded connect/play can interleave with a teardown
        // (C2/C4). Held until start returns; legal across the spawn_blocking awaits
        // below because it is a tokio (not std) guard.
        let (_lifecycle, _picks) = self.start_custody(&params, requested, None).await?;
        self.lifecycle_jobs.check_open()?;
        self.prepare_orientation(&mut params)?;
        self.lock_output(&mut params)?;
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
        self.lifecycle_jobs
            .while_open(|| self.claim_start(&params, StartOrigin::Operator, Launch::Fresh))?;
        self.launch_graph(
            params,
            StartOrigin::Operator,
            None,
            None,
            Launch::Fresh,
            requested,
        )
        .await
    }

    pub(super) async fn start_attempt_impl(
        &self,
        mut params: StartParams,
        id: StartAttemptId,
        connection: StartConnection,
        proofs: Option<Vec<String>>,
    ) -> Result<StartResult, EngineError> {
        let requested = Instant::now();
        self.inner.lock().reservations.check(&id, connection)?;
        let (_lifecycle, _picks) = self
            .start_custody(&params, requested, Some((&id, connection)))
            .await
            .inspect_err(|_| self.inner.lock().reservations.consume(&id))?;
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
        let binding = match self
            .prepare_orientation(&mut params)
            .and_then(|()| self.lock_output(&mut params))
        {
            Err(error) => Err(error),
            Ok(()) => match proofs {
                Some(proofs) => self.bind_mic_start(&params, proofs).await,
                None => Ok(None),
            },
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
            self.admit_locked(&mut inner)?;
            self.kept_capture.reset_idle();
            let owner = AttemptOwner::new(id, connection);
            inner.attempt_owner = Some(Arc::clone(&owner));
            *self.known_good.lock() = Default::default();
            inner.last_release_deadline = None;
            self.preview_leg.capture_geometry().forget_undo();
            // A new identity clears the previous stream's end.
            inner.last_end = None;
            self.project(&mut inner, StreamState::Starting, Step::Path(CutIn::Launch));
            self.publish_lifecycle(
                &inner,
                Event::status(StreamState::Starting, false, None).with_attempt(inner.attempt_id()),
            );
            Ok(owner)
        })?;
        self.launch_graph(
            params,
            StartOrigin::Operator,
            Some(owner),
            binding,
            Launch::Fresh,
            requested,
        )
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
        let microphones = self.microphone_origin(origin, binding.as_deref());
        self.validate_start_config(&params, microphones, binding.as_deref())?;
        let launch = if origin == StartOrigin::Operator {
            Launch::Apply
        } else {
            Launch::Recovery
        };
        self.claim_start(&params, origin, launch)?;
        self.launch_graph(params, origin, None, binding, launch, Instant::now())
            .await
    }

    /// Every admission (scoped, legacy, rebuild) first finishes an unwound end
    /// publication, then checks vacancy, in the caller's `inner` section.
    fn admit_locked(&self, inner: &mut Inner) -> Result<(), EngineError> {
        self.publish_end(inner);
        inner.check_vacant()
    }

    /// A fresh operator Start creates a legacy identity. A transaction's rebuild
    /// never does: it re-uses the transaction's own identity and is refused once
    /// that has ended or a Stop cuts into it, so no Stop's stream restarts under
    /// a new identity and no Starting follows a Stop's Stopping.
    fn claim_start(
        &self,
        params: &StartParams,
        origin: StartOrigin,
        launch: Launch,
    ) -> Result<(), EngineError> {
        let mut inner = self.inner.lock();
        if launch.owns_identity() {
            self.admit_locked(&mut inner)?;
        } else {
            self.publish_end(&mut inner);
            // A Stop that cuts into the rebuild decides first, whatever the
            // change's projection reads.
            if inner.stop_cuts_in(launch.cut_in()) {
                return Err(EngineError::StartCancelled);
            }
            if inner.start_fenced() {
                return Err(EngineError::AlreadyStreaming);
            }
            // An Apply whose identity has ended goes terminal; recovery's
            // Internal rebuilds never created an identity at base either.
            if launch == Launch::Apply && inner.current_record().is_none() {
                return Err(EngineError::StartCancelled);
            }
        }
        self.validate_start_encoder(params)?;
        self.kept_capture.reset_idle();
        if launch.owns_identity() {
            inner.legacy_stream = Some(super::start_attempt::LegacyStream::new()?);
            *self.known_good.lock() = Default::default();
            inner.last_release_deadline = None;
            self.preview_leg.capture_geometry().forget_undo();
            inner.last_end = None;
        }
        self.project(
            &mut inner,
            StreamState::Starting,
            Step::Path(launch.cut_in()),
        );
        if origin == StartOrigin::Operator {
            self.publish_lifecycle(
                &inner,
                Event::status(StreamState::Starting, false, None).with_attempt(inner.attempt_id()),
            );
        }
        Ok(())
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

    /// Awaited straight through: never wrap it in a `timeout`, `select!` or abort.
    async fn launch_graph(
        &self,
        mut params: StartParams,
        origin: StartOrigin,
        initial: Option<Arc<AttemptOwner>>,
        binding: Option<Arc<BoundAudio>>,
        launch: Launch,
        requested: Instant,
    ) -> Result<StartResult, EngineError> {
        let attempt_id = self.inner.lock().attempt_id();
        let rebuilding = !launch.owns_identity();
        #[cfg(test)]
        self.runner.seams.before_admission().await;
        let cancel = Some(self.claim_graph_admission(launch.cut_in())?);
        let until = self.inner.lock().rebuild.rollback_until;
        let cancelled = || {
            until.is_some_and(|end| Instant::now() >= end)
                || initial
                    .as_ref()
                    .is_some_and(|owner| owner.cancelled.load(Ordering::Acquire))
                || cancel.as_ref().is_some_and(|token| token.check().is_err())
        };
        let algo = params.bitrate.balancer;
        let inputs = self
            .handoff_inputs(
                &mut params,
                launch,
                initial.is_some(),
                binding.as_deref(),
                requested,
                cancelled,
            )
            .await?;
        // Start the graph's budget before video preflight, not at its first
        // audio open. Candidate and rollback each reach this same boundary.
        let capture = binding.as_ref().map(|plan| {
            let due = Instant::now() + self.change_deadlines.lock().build();
            plan.for_graph(until.map_or(due, |end| end.min(due)), cancel.clone())
        });
        let release = capture.as_ref().and_then(|plan| plan.capture_owner());
        let build = |params: &StartParams| {
            self.traced_build(params, || {
                self.make_session(
                    params,
                    inputs.audio_backend,
                    origin,
                    capture.clone(),
                    super::audio::AudioSafety {
                        cancel: cancel.clone(),
                        kept: Some(Arc::clone(&self.kept_capture)),
                    },
                )
            })
        };
        let result = blocking_launch_work(rebuilding, || self.build_or_replace(&mut params, build));
        let mut session = match result {
            Ok(s) => s,
            Err(error) => {
                if let Some(release) = release.or_else(|| {
                    (!self.kept_capture.unrelated_free()).then(|| Arc::clone(&self.kept_capture))
                }) {
                    self.retire_failed_capture(release, launch);
                    return Err(error);
                }
                return Err(self.fail_launch(error, None, launch));
            }
        };
        if let Some(token) = &cancel {
            session.egress.reconnect_cancel = Arc::clone(token);
        }
        if release.as_ref().is_some_and(|owner| !owner.finish_build()) {
            #[cfg(test)]
            if let Some(owner) = &release {
                owner.timing.note("graph build deadline reached");
            }
            self.retire_failed_start(session, launch);
            return Err(super::mic_routes::unavailable());
        }
        if cancelled() {
            self.retire_failed_start(session, launch);
            return Err(EngineError::StartCancelled);
        }

        // During a locked Restore, a fallback leg would send the backup at
        // the primary's size. Reject it before connecting or playing.
        if origin == StartOrigin::Internal
            && params.locked_size.is_some()
            && params
                .input_id
                .as_ref()
                .is_some_and(|id| id != &session.active)
            && self.inner.lock().rate_adapt_restore_pending
        {
            self.retire_failed_start(session, launch);
            return Err(EngineError::Internal(
                "primary unavailable during restore".into(),
            ));
        }

        // Offload the transport connect off the async worker: the SRT/SRTLA
        // handshake can block for seconds on a flaky link, and every other IPC
        // call (and the watchdog ping) must stay answerable meanwhile. The
        // unconnected transport was made in build_session; we connect it here.
        let connected = self
            .connect_graph(&params, &mut session, cancel.clone().filter(|_| rebuilding))
            .await;
        let result = if connected.is_ok() { "ok" } else { "failed" };
        session.launch_stage("handover", result, until);
        if let Err(e) = connected {
            return Err(self.fail_built(e, session, launch).await);
        }
        if cancelled() {
            self.retire_failed_start(session, launch);
            return Err(EngineError::StartCancelled);
        }
        let camera_origin = self.camera_origin(origin, params.input_id.as_deref());
        let opened = open_node_cameras(
            Arc::clone(&session.picture.graph),
            session.pipeline.clone(),
            session.mic_release.clone(),
            until,
        );
        let checked = opened.await.and_then(|()| {
            let on_air = self.on_air_request(params.input_id.as_deref());
            blocking_launch_work(rebuilding, || {
                session.refuse_moved_cameras(camera_origin, on_air.as_deref())
            })?;
            self.refuse_lost_main(&session)
        });
        if let Err(error) = checked {
            return Err(self.fail_built(error, session, launch).await);
        }

        let restoring =
            origin == StartOrigin::Internal && self.inner.lock().rate_adapt_restore_pending;
        let strict = camera_origin == StartOrigin::Operator || restoring;
        let mut pattern_notice = None;
        let request = async {
            if restoring
                && params
                    .input_id
                    .as_ref()
                    .is_some_and(|id| id != &session.active)
            {
                return Err(EngineError::Internal(
                    "primary unavailable during restore".into(),
                ));
            }
            let due = session.arm_and_play(strict, until, cancel.clone()).await?;
            let refusable = launch == Launch::Apply && !self.inner.lock().rebuild.restoring;
            pattern_notice = session.start_pattern(refusable, &cancelled).await?;
            self.wait_for_publisher(&mut session, launch, due, requested, &cancelled)
                .await
        }
        .await;
        let video_due = match request {
            Ok(due) => due,
            Err(error) => {
                let error = self.playback_error(&session, error, cancelled());
                return Err(self.fail_built(error, session, launch).await);
            }
        };
        if cancelled() {
            self.retire_failed_start(session, launch);
            return Err(EngineError::StartCancelled);
        }
        // Silence and black flow without a publisher, so reaching PLAYING is no proof of one.
        if let Some(flow) = session
            .srt
            .as_ref()
            .map(super::network::standby::SrtLeg::flow)
        {
            let token = cancel.clone();
            let seen = tokio::task::spawn_blocking(move || {
                flow.wait_first(video_due, || match &token {
                    Some(token) if token.check().is_err() => Err(EngineError::StartCancelled),
                    _ => Ok(()),
                })
            })
            .await
            .unwrap_or_else(|error| {
                Err(EngineError::Internal(format!(
                    "SRT video wait failed: {error}"
                )))
            });
            if let Err(error) = seen {
                return Err(self.fail_built(error, session, launch).await);
            }
        }
        #[cfg(test)]
        self.runner.seams.after_playing().await;

        if let Some(audit) = session.pixel_audit.as_ref() {
            if let Err(error) = audit.violation() {
                let error = EngineError::ParamsInvalid(error.to_string());
                return Err(self.fail_built(error, session, launch).await);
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
                        .and(inputs.meter_mode.alsa_device())
                        .map(str::to_string)
                }),
        );
        self.audio_meter_confirm_stream(true);

        // Publish both preflight and last-moment losses after Streaming.
        let mut notices = start_notices(&session);
        notices.extend(pattern_notice);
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
        let locked_size = params.locked_size.clone();
        if launch.owns_identity() {
            if let Some(read) = session.reserve_sources() {
                read.poll();
            }
        }
        {
            let mut inner = loop {
                let inner = self.inner.lock();
                if cancelled() {
                    drop(inner);
                    self.retire_failed_start(session, launch);
                    return Err(EngineError::StartCancelled);
                }
                if !launch.owns_identity() || session.picture.reserve_start() {
                    break inner;
                }
                drop(inner);
                // Drain the one final watch sample and errors racing reservation.
                // Each pass consumes a notice or removes an open. No new poll,
                // wait, or replacement is allowed on a fresh Start.
                if !session.reconcile_start_losses(&mut notices) {
                    return Err(self
                        .fail_built(
                            EngineError::Internal("program revoked before Start".into()),
                            session,
                            launch,
                        )
                        .await);
                }
            };
            if launch.owns_identity() {
                self.known_good
                    .lock()
                    .propose_target(super::change_policy::KnownGoodTarget {
                        mode_owner: session.preset_owner(),
                        params: params.clone(),
                        input_identity: None,
                        bound_audio: binding.clone(),
                    });
            }
            if initial.is_some() {
                record_operator_start(&mut inner, &params);
                inner.intent.bound_audio.clone_from(&binding);
            }
            inner.join_cameras(&mut session, &params);
            inner.counter += 1;
            if launch.owns_identity() {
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
            self.spawn_workers(&mut session, algo, inner.rebuild.device_free);
            inner.assembling = None;
            inner.session = Some(session);
            self.project(
                &mut inner,
                StreamState::Streaming,
                Step::Path(launch.cut_in()),
            );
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
        for notice in notices {
            self.publish(notice);
        }

        Ok(StartResult {
            locked_size,
            session_id,
            state: StreamState::Streaming,
            session_audio,
        })
    }

    /// Connect `session`, unless it goes on with the connection of the graph it replaces, or
    /// with the reconnect of an uplink that is down. Only a fresh Start always needs its dial.
    async fn connect_graph(
        &self,
        params: &StartParams,
        session: &mut Session,
        cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    ) -> Result<(), EngineError> {
        let (link, uplink, until) = {
            let inner = self.inner.lock();
            let own = &inner.rebuild;
            (own.link.clone(), own.uplink.clone(), own.rollback_until)
        };
        let kept = link.is_some_and(|link| blocking_launch_work(true, || link.hand_over(session)));
        session.pace_from_ceiling();
        if kept || uplink.hand_over(session) {
            return Ok(());
        }
        let transport = Arc::clone(&session.transport);
        let tcfg = self.transport_config(params);
        let progress = self.lifecycle.progress();
        progress();
        let interrupt = cancel.clone();
        let mut dial = tokio::task::spawn_blocking(move || {
            cerastream_transport::progress::reporting(progress, || match cancel.as_deref() {
                Some(cancel) => transport.start_cancellable(&tcfg, cancel),
                None => transport.start(&tcfg),
            })
        });
        // Interrupt the handshake, never abandon its native owner.
        let result = match (until, interrupt) {
            (Some(end), Some(token)) => {
                match tokio::time::timeout_at(end.into(), &mut dial).await {
                    Ok(result) => result,
                    Err(_) => {
                        token.cancel();
                        dial.await
                    }
                }
            }
            _ => dial.await,
        };
        let dialled = result
            .map_err(|error| EngineError::Internal(format!("connect task failed: {error}")))?;
        uplink
            .settle(session, dialled)
            .map_err(|error| EngineError::Internal(format!("transport connect: {error}")))
    }
    #[cfg(test)]
    pub(crate) fn spawn_threads(&self, session: &mut Session, algo: BalancerAlgorithm) {
        self.spawn_workers(session, algo, false);
    }

    /// Start the per-session control threads. The BUS watch (error propagation +
    /// EOS handling) always starts; the adaptive-bitrate thread starts ONLY for a
    /// transcode session — a passthrough graph has no encoder to drive, so the loop
    /// would have nothing to adapt and the plan splits the two startups apart.
    #[allow(
        clippy::expect_used,
        reason = "the wire BalancerAlgorithm enum maps exhaustively to supported runner algorithms"
    )]
    fn spawn_workers(&self, session: &mut Session, algo: BalancerAlgorithm, defer_audio: bool) {
        if let Some(encoder) = session.encoder.clone() {
            let cfg = self.cfg.lock().clone();
            let live = session.bounds.get();
            let bitrate_cfg = bitrate_config(&cfg, live.min_kbps, live.max_kbps, algo);
            let (latency_ms, packet_bytes) = match cfg.srt.relay_protocol {
                RelayProtocol::Srt | RelayProtocol::Srtla => {
                    // Egress splits each mux buffer separately. Include the short
                    // tail when estimating media bytes per queued packet.
                    let link = &session.transport_cfg;
                    let packets = PAYLOAD_FULL.div_ceil(link.effective_payload_size().max(1));
                    (link.resolve_latency().applied, PAYLOAD_FULL / packets)
                }
                RelayProtocol::Rist => (cfg.srt.latency as i32, PAYLOAD_FULL),
            };
            let runner = BalancerRunner::new(&bitrate_cfg, None, latency_ms, packet_bytes as i32)
                .expect("balancer algorithm is a known kind");

            let transport = Arc::clone(&session.transport);
            let unit = session.bitrate_unit;
            let property = session.bitrate_property;
            let bounds = Arc::clone(&session.bounds);
            let bus = self.bus.get().cloned();
            let origin = self.origin;
            let stop = Arc::clone(&session.bitrate_stop);
            let egress = session.egress.clone();
            let fps = session.encode_framerate;
            session.bitrate_thread = Some(thread::spawn(move || {
                let mut recover = recovery_keyframes(&encoder, fps, &egress);
                bitrate_loop(
                    transport,
                    |kbps| set_encoder_bitrate(&encoder, property, unit, kbps),
                    &mut recover,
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
            let capture_errors = CaptureErrorRouter::new(Arc::clone(&self.inner), gst_bus.clone())
                .with_kept(Arc::clone(&self.kept_capture));
            let stop = Arc::clone(&session.bus_stop);
            session.bus_thread = Some(thread::spawn(move || {
                bus_loop(gst_bus, bus, levels, capture_errors, stop);
            }));
        }

        if !defer_audio {
            self.spawn_audio(session);
        }

        // The ONE exclusive egress worker (ADR-0009 §7.2). Everything that touches
        // `transport.send`/`start`/`stop` for this session runs on it — live
        // egress, reconnect, and replay alike — because a single unpaced
        // `srt_send` was measured blocking ~2.0 s and that cannot sit on the
        // thread that pets `WatchdogSec`.
        let worker = EgressWorker {
            recovery_enabled: self.recovery_enabled(session),
            transport: Arc::clone(&session.transport),
            spool: session.spool.clone(),
            liveness: Arc::clone(&session.liveness),
            reconnect_request: Arc::clone(&session.reconnect_request),
            handles: session.egress.clone(),
            latency_ms: u32::try_from(session.transport_cfg.resolve_latency().applied)
                .unwrap_or_default(),
            payload_size: session.transport_cfg.effective_payload_size(),
            ctx: super::egress::EgressCtx {
                trace: session.picture.graph.state.lock().trace.clone(),
                ..self.egress_ctx()
            },
        };
        session.egress_thread = Some(thread::spawn(move || egress_loop(worker)));
        session.trace_delivery("spawn_threads", "started");
    }

    pub(super) fn spawn_audio(&self, session: &mut Session) {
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
    }

    pub(super) fn recovery_enabled(&self, session: &Session) -> bool {
        use cerastream_core::{config::RelayProtocol, graph::SourceKind};

        session.encoder.is_some()
            && session.spool.is_none()
            && matches!(
                self.relay_protocol(),
                RelayProtocol::Srt | RelayProtocol::Srtla
            )
            && !matches!(
                super::hardware::source_kind_from_pipeline(&session.active_profile),
                Ok(SourceKind::RtmpLocalhost)
            )
    }
}

pub(super) fn recovery_keyframes<'a>(
    encoder: &'a gst::Element,
    fps: f64,
    egress: &'a super::egress::EgressHandles,
) -> impl FnMut(Duration) + 'a {
    let interval = ["key-int-max", "gop", "gop-size", "iframeinterval"]
        .into_iter()
        .find_map(|name| {
            encoder.find_property(name)?;
            let value = encoder.property_value(name);
            value
                .get::<u32>()
                .map(f64::from)
                .ok()
                .or_else(|| value.get::<i32>().map(f64::from).ok())
        })
        .filter(|frames| *frames > 0.0)
        .and_then(|frames| Duration::try_from_secs_f64(frames / fps).ok())
        .unwrap_or(Duration::from_secs(2));
    let mut next = Duration::ZERO;
    move |now| {
        if !egress.recovery_keyframe.load(Ordering::Acquire) {
            return;
        }
        #[cfg(test)]
        {
            let checkpoint = egress.before_keyframe_claim.lock().take();
            if let Some(checkpoint) = checkpoint {
                checkpoint();
            }
        }
        if egress.recovery_keyframe.swap(false, Ordering::Acquire)
            && now >= next
            && !egress.stop.load(Ordering::Acquire)
            && !egress.sends_closed.load(Ordering::Acquire)
            && !egress.down.load(Ordering::Acquire)
            && egress.reconnect_cancel.check().is_ok()
        {
            next = now.saturating_add(interval);
            if !matches!(super::encode::request_keyframe(encoder), Ok(true)) {
                cerastream_core::jlog!(Warning, "program encoder refused recovery keyframe");
            }
        }
    }
}

/// Launch work that blocks (sysfs reads, probes, graph edits): off the async
/// worker while a rebuild runs on a multi-thread runtime, inline otherwise.
fn blocking_launch_work<T>(rebuilding: bool, work: impl FnOnce() -> T) -> T {
    if rebuilding
        && tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(work)
    } else {
        work()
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
