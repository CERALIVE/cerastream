//! Live-session graph assembly extracted from the session concern (E5, no
//! behavior change).
//!
//! Builds the transcode session graph — the field-driven encode tail, the
//! network/capture leg splicing, and the switched program-audio branch. As a
//! child module it reaches the engine's private state and the sibling concern
//! helpers directly; the session facade's `build_session` dispatches here.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, OnceLock};

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

#[cfg(test)]
use cerastream_core::config::AudioBackend;
use cerastream_core::graph::RealizedGraph;
use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
use cerastream_core::preview::{splice_preview, PreviewEvent, PreviewSourceFailure};
use cerastream_core::switching::{SwitchEngine, SwitchPolicy};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::ActiveEncode;
#[cfg(test)]
use cerastream_ipc::messages::AudioConfig;
use cerastream_ipc::messages::{PreviewEncodeFallback, PreviewEncodeMode, StartParams};
use cerastream_transport::reconnect::ReconnectEpisode;

use crate::audio::{resolve_audio_plan, AudioPlan, DeviceModeNeedsDevice};

use super::audio::{
    attach_device_audio_initial, attach_silence_audio, audio_device_unavailable,
    initial_audio_delay_ms, probe_program_audio, realize_audio_source, resolve_selected_audio,
    AudioSourceFactory, DeviceAudioAttach, InitialAudio, ProgramAudioBranch, ResolvedAudioDevice,
    AUDIO_SILENCE_LEG_ID,
};
use super::audio_mix::ProgramAudioBuild;
use super::bitrate_bounds::{BitrateBounds, LiveBitrateBounds};
use super::capture::{
    network_leg, requested_capture_mode, CaptureIntent, CaptureLegBuild, CaptureLegTarget,
};
use super::capture_rebind::{CaptureRebindCtx, SplicedCapture};
use super::capture_resilience::capture_start_policy::{plan_initial_active, InitialActive};
use super::capture_resilience::StartOrigin;
use super::composition::CompositionSelection;
use super::egress::EgressHandles;
use super::encode::{
    build_composition_tail_spec, build_encode_tail_spec, encoder_bitrate_property,
    encoder_bitrate_unit, leg_output_caps, map_graph_error, resolved_encode_wire,
    set_encoder_bitrate, video_codec_label, VIDEO_COMPOSITOR_NAME,
};
use super::encoder_health::EncoderHealth;
use super::hardware::VIDEO_SWITCH_NAME;
use super::network::{
    network_embedded_audio_enabled, resolve_network_audio_branch, splice_network_leg,
};
use super::pipeline::{attach_appsink, attach_switch_metrics, build_leg};
use super::platform_plan::PlatformPlan;
use super::probe::NetworkCodecCell;
use super::session::ResolvedEncode;
use super::session_switch::failover_leg;
use super::stream_cameras::StreamCameras;
use super::{Engine, Leg, Session, SessionMode, SwitchMetrics, LEG_A, LEG_B, STANDBY_LEG_ID};

type SingleProgramAudio = (Option<Arc<Mutex<ProgramAudioBranch>>>, Option<String>);

fn switch_and_caps(
    pipeline: &gst::Pipeline,
    out_caps: &str,
) -> Result<(gst::Element, gst::Caps), EngineError> {
    let switch = pipeline
        .by_name(VIDEO_SWITCH_NAME)
        .ok_or_else(|| EngineError::Internal("realized graph has no video switch".to_string()))?;
    let caps = gst::Caps::from_str(out_caps)
        .map_err(|e| EngineError::Internal(format!("output caps: {e}")))?;
    Ok((switch, caps))
}

#[cfg(test)]
#[path = "tests/live_preview_tail.rs"]
mod live_preview_tail_tests;
#[cfg(test)]
#[path = "tests/preview_router.rs"]
mod preview_router_tests;

fn network_encode(
    params: &StartParams,
    active: String,
    gop: (&str, Option<u64>),
    reason: Option<&str>,
    encode: ActiveEncode,
) -> ActiveEncode {
    ActiveEncode {
        picture_shape: params.picture_shape,
        tier: super::output_size::tier(params.picture_shape, &encode.resolution),
        active_input: Some(active),
        passthrough: Some(false),
        gop_probe_outcome: Some(gop.0.to_string()),
        gop_probe_ms: gop.1,
        route_reason: reason.map(str::to_owned),
        ..encode
    }
}

fn passive_leg(id: String, sink_pad: gst::Pad) -> Leg {
    Leg {
        id,
        sink_pad,
        elements: Vec::new(),
        is_capture: false,
        held_device: None,
        source_mode: None,
    }
}

pub(super) fn buffer_time(pad: &gst::Pad, info: &gst::PadProbeInfo<'_>) -> Option<gst::ClockTime> {
    let segment = pad.sticky_event::<gst::event::Segment>(0)?;
    segment
        .segment()
        .downcast_ref::<gst::ClockTime>()?
        .to_running_time(info.buffer()?.pts()?)
}

// An earlier inactive buffer arms a timeout that can discard the first SRT
// picture. Queue black from that picture's running time, not its output time:
// it must already be waiting if the reader fails as the picture goes on air.
fn prime_srt_fallbacks(legs: &[Leg], initial: &str) {
    let first = Arc::new(OnceLock::new());
    for leg in legs {
        let first = Arc::clone(&first);
        let publisher = leg.id == initial;
        leg.sink_pad
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if publisher {
                    let Some(time) = buffer_time(pad, info) else {
                        return gst::PadProbeReturn::Ok;
                    };
                    first.get_or_init(|| time);
                } else if first
                    .get()
                    .is_none_or(|start| buffer_time(pad, info) < Some(*start))
                {
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Remove
            });
    }
}

fn realized_program_elements(
    graph: &RealizedGraph,
) -> Result<(gst::Element, gst::Element), EngineError> {
    let encoder = graph
        .encoder()
        .ok_or_else(|| EngineError::Internal("realized graph has no encoder".to_string()))?
        .element()
        .clone();
    let sink = graph
        .program_sink()
        .ok_or_else(|| EngineError::Internal("realized graph has no program sink".to_string()))?
        .element()
        .clone();
    Ok((encoder, sink))
}

fn realized_program_mux(pipeline: &gst::Pipeline) -> Result<gst::Element, EngineError> {
    pipeline
        .by_name("mux")
        .ok_or_else(|| EngineError::Internal("realized graph has no program mux".to_string()))
}

/// The two test pictures play only while they are wanted ([`super::pattern`]). Black, the
/// passive standby leg, always follows the pipeline: a program that lost its last camera has
/// to show it at once. `session_switch.rs::switchable_leg` keeps it out of every operator
/// roster and admission.
fn add_synthetic_legs(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: gst::Caps,
    plan: PlatformPlan,
    legs: &mut Vec<Leg>,
    picture: &mut super::launch_watch::Picture,
    program: &Arc<Mutex<SwitchMetrics>>,
) -> Result<(), EngineError> {
    for ((id, pattern), colorimetry) in [
        (LEG_A, "bt709"),
        (LEG_B, "2:4:7:1"),
        ((STANDBY_LEG_ID, "black"), "bt709"),
    ] {
        let mut output = caps.clone();
        output.make_mut().set("colorimetry", colorimetry);
        let (pad, elements) = build_leg(pipeline, switch, &output, legs.len(), pattern, plan)?;
        if id != STANDBY_LEG_ID {
            picture.add_pattern(id, &pad, elements, program);
        }
        legs.push(passive_leg(id.to_string(), pad));
    }
    Ok(())
}

// A synthetic placeholder produces frames too. It cannot prove that a
// camera Apply succeeded after the requested target failed readiness.
fn check_selected_capture(
    selected: Option<&str>,
    origin: StartOrigin,
    degraded: &[cerastream_ipc::error::CaptureCauseEntry],
) -> Result<(), EngineError> {
    if origin == StartOrigin::Operator {
        if let Some(failed) = degraded
            .iter()
            .find(|entry| selected == Some(entry.device.as_str()))
        {
            return Err(super::held_devices::camera_unavailable(
                &failed.device,
                failed.cause,
                "did not pass capture readiness",
            ));
        }
    }
    Ok(())
}

fn initial_switch_engine(legs: &[Leg], initial: &str) -> Result<SwitchEngine, EngineError> {
    let mut engine = SwitchEngine::new(SwitchPolicy::default());
    for leg in legs {
        engine
            .add_source(&leg.id)
            .and_then(|events| {
                // A test picture is ready once it plays, not before.
                if leg.id != initial && super::pattern::is_pattern(leg) {
                    Ok(events)
                } else {
                    engine.pre_rolled(&leg.id)
                }
            })
            .map_err(|e| EngineError::Internal(format!("switch engine setup: {e}")))?;
    }
    engine
        .switch_to(initial)
        .map_err(|e| EngineError::Internal(format!("initial switch: {e}")))?;
    Ok(engine)
}

/// A refused pick of a fresh Start, or of a change to a new camera, gets a provisional
/// pad only until the final check rejects the launch. A rebuild of a live stream
/// ([`Engine::camera_origin`]) goes on as after any camera loss: on the ranked backup,
/// else on standby.
fn initial_leg_for_origin(
    origin: StartOrigin,
    has_capture_context: bool,
    legs: &[Leg],
    planned: &InitialActive,
) -> String {
    if origin == StartOrigin::Internal
        && has_capture_context
        && (planned.degraded_selected.is_some() || !legs.iter().any(|leg| leg.is_capture))
    {
        failover_leg(legs, None).unwrap_or_else(|| STANDBY_LEG_ID.to_string())
    } else {
        planned
            .active
            .clone()
            .unwrap_or_else(|| LEG_A.0.to_string())
    }
}

pub(super) fn finish_standby_start(session: &mut Session) {
    if session
        .srt
        .as_ref()
        .is_some_and(|srt| srt.id() == session.active)
    {
        prime_srt_fallbacks(&session.legs, &session.active);
    }
    if session.active == STANDBY_LEG_ID {
        session.record_standby();
    }
}

/// The leg a Start goes live on among `legs` once `degraded` dropped out, selected
/// on `switch`, with the switch engine that starts there; records whether the
/// operator's own pick is the one that degraded. The build and the activation
/// fence (`Session::refuse_moved_cameras`) decide it alike.
pub(super) fn initial_selection(
    origin: StartOrigin,
    requested: Option<&str>,
    switch: &gst::Element,
    legs: &[Leg],
    degraded: &[String],
    rebind: Option<&mut CaptureRebindCtx>,
) -> Result<(String, SwitchEngine), EngineError> {
    let initial_active = plan_initial_active(legs, requested, degraded);
    let initial = initial_leg_for_origin(origin, rebind.is_some(), legs, &initial_active);
    if let Some(ctx) = rebind {
        ctx.degraded_selected = initial_active
            .degraded_selected
            .filter(|_| origin == StartOrigin::Operator);
    }
    select_initial_pad(switch, legs, &initial)?;
    let switch_engine = initial_switch_engine(legs, &initial)?;
    Ok((initial, switch_engine))
}

fn select_initial_pad(
    switch: &gst::Element,
    legs: &[Leg],
    initial: &str,
) -> Result<(), EngineError> {
    let pad = legs
        .iter()
        .find(|leg| leg.id == initial)
        .map(|leg| &leg.sink_pad)
        .ok_or_else(|| EngineError::DeviceNotFound(initial.to_string()))?;
    switch
        .set_property_checked("active-pad", pad)
        .map_err(super::encode::property_error)
}

impl ResolvedEncode {
    fn program_tail(
        &self,
        params: &StartParams,
    ) -> Result<cerastream_core::graph::GraphSpec, EngineError> {
        match params.composition.as_ref() {
            Some(composition) => {
                build_composition_tail_spec(&self.base, self.video, composition.layout, self.output)
            }
            None => build_encode_tail_spec(&self.base, self.video),
        }
    }
}

impl Engine {
    /// The origin a launch's camera decisions follow. A settings change rebuilds a
    /// stream already on air, as the engine's own rebuilds do, so a camera it cannot
    /// play is a live loss there too: the ranked backup, else black standby, carries
    /// the stream while that camera stays rejoinable. A fresh Start refuses an
    /// unavailable pick, and so does a change to a camera the operator has not picked,
    /// which then rolls back. Its rollback restores the stream it replaced and is never
    /// refused; a camera proven earlier counts nowhere else, except as the operator's
    /// pick under the ID a mode switch followed it to.
    pub(super) fn camera_origin(
        &self,
        origin: StartOrigin,
        requested: Option<&str>,
    ) -> StartOrigin {
        let inner = self.inner.lock();
        if !inner.change_in_flight || origin == StartOrigin::Internal {
            return origin;
        }
        let intended = inner.intent.intended.as_ref();
        let picked = |id: &str| {
            intended.and_then(|p| p.input_id.as_deref()) == Some(id)
                || inner.rebuild.followed.as_deref() == Some(id)
        };
        if inner.rebuild.restoring || requested.is_none_or(picked) {
            StartOrigin::Internal
        } else {
            origin
        }
    }

    /// The origin a launch's microphone decisions follow. A rollback puts back a stream
    /// that was on air, and an unplugged USB camera takes its own microphone along: one the
    /// rollback cannot open is a live loss, silent until it returns. Every other launch
    /// keeps its own rule. So does a microphone whose route was verified before Start: a
    /// rollback refuses it without its proof.
    pub(super) fn microphone_origin(
        &self,
        origin: StartOrigin,
        bound: Option<&super::mic_routes::BoundAudio>,
    ) -> StartOrigin {
        let verified = bound.is_some_and(|bound| bound.capture_release().is_some());
        if !verified && self.inner.lock().rebuild.restoring {
            StartOrigin::Internal
        } else {
            origin
        }
    }

    /// The camera a launch asks to put on air. A rollback rebuilds the proven graph as
    /// proven, its camera keeping the capture route it was proven with, but puts back
    /// the operator's current pick: a live switch moves the program, never the proven
    /// settings. While camera recovery is pending, the rollback keeps the backup that
    /// was on air, its own target, and one that stands in for a layout or passthrough
    /// whose camera is gone keeps the camera it stands in with. Every other launch asks
    /// for its own pick.
    pub(super) fn on_air_request(&self, requested: Option<&str>) -> Option<String> {
        let inner = self.inner.lock();
        let pick = inner
            .intent
            .intended
            .as_ref()
            .and_then(|p| p.input_id.clone());
        let restored = inner.rebuild.followed.clone().or(pick);
        let rebuild = &inner.rebuild;
        let restored =
            restored.filter(|_| rebuild.restoring && !rebuild.backing_up && !rebuild.stood_in);
        // Settings that name no camera still go back to the one that passthrough lost.
        let lost = inner.suspended_pick().map(|own| own.id().to_owned());
        let lost = lost.filter(|_| rebuild.restoring || rebuild.stands_in);
        let asked = restored.or_else(|| requested.map(str::to_string));
        asked.or(lost)
    }

    fn realize_transcode_tail(
        &self,
        tail: &cerastream_core::graph::GraphSpec,
        profile: cerastream_core::graph::PlatformProfile,
        video: cerastream_core::graph::VideoCodec,
    ) -> Result<
        (
            RealizedGraph,
            Option<cerastream_core::graph::Rk3588PipelineAudit>,
        ),
        EngineError,
    > {
        let realized = RealizedGraph::realize_in(tail, super::launch_watch::pipeline())
            .map_err(|error| map_graph_error(error, profile, video))?;
        let audit = self
            .plan
            .sealed()
            .then(|| cerastream_core::graph::Rk3588PipelineAudit::install(realized.pipeline()));
        Ok((realized, audit))
    }

    fn prepare_preview_tail(
        &self,
        tail: &mut cerastream_core::graph::GraphSpec,
        size: (u32, u32),
    ) -> Result<
        (
            Option<tokio::sync::broadcast::Sender<cerastream_core::preview::PreviewEvent>>,
            super::preview_encode::PreviewEncodeResolution,
        ),
        EngineError,
    > {
        let publisher = self.preview_publisher.get();
        let sealed_preview = self.plan.sealed() && publisher.is_some();
        let preview_encode = self.resolve_preview_preference(sealed_preview, size);
        // A refused hardware encoder leaves the branch out on every plan; a
        // sealed plan also refuses software and a missing RGA scaler.
        let unavailable = match &preview_encode.encode {
            Err(PreviewEncodeFallback::FactoryMissing) => Some("encoder-factory-missing"),
            Err(PreviewEncodeFallback::PropertyFailure { .. }) => Some("encoder-property-rejected"),
            Ok(_) if !sealed_preview => None,
            Ok(_) if !preview_encode.is_hardware() => Some("hardware-not-declared"),
            Ok(_) if gst::ElementFactory::find(preview_encode.scaler).is_none() => {
                Some("scaler-factory-missing")
            }
            Ok(_) => None,
        };
        let mut leg = preview_encode
            .leg_spec(self.platform)
            .filter(|_| publisher.is_some() && unavailable.is_none());
        if let Some(leg) = &mut leg {
            (leg.width, leg.height) = size;
            splice_preview(tail, leg)
                .map_err(|error| EngineError::Internal(format!("preview leg splice: {error}")))?;
        }
        let spliced = leg.is_some();
        if self.plan.sealed() {
            cerastream_core::graph::audit_rk3588_graph(tail)
                .map_err(|error| EngineError::ParamsInvalid(error.to_string()))?;
        }
        if let Some(publisher) = publisher {
            let (requested, reason) = match preview_encode.requested {
                PreviewEncodeMode::Software => ("software", "software-path-not-permitted"),
                PreviewEncodeMode::Hardware => ("hardware", "hardware-preview-unavailable"),
            };
            let scope = if sealed_preview {
                "rk3588-live-preview"
            } else {
                "live-preview"
            };
            if let Some(detail) = unavailable {
                self.preview_leg.mark_session_preview_unavailable();
                let _ = publisher.send(PreviewEvent::SourceFailed(
                    PreviewSourceFailure::PipelineFailed,
                ));
                let preflight = preview_encode.encode.as_ref().err();
                cerastream_core::jlog!(
                    Warning,
                    "{scope} requested={requested} decision=unavailable reason={reason} detail={detail} preflight={preflight:?}"
                );
            } else if sealed_preview && preview_encode.requested == PreviewEncodeMode::Software {
                cerastream_core::jlog!(
                    Warning,
                    "rk3588-live-preview requested={requested} decision=hardware reason={reason}"
                );
            }
        }
        Ok((
            publisher.filter(|_| spliced).cloned(),
            preview_encode.attached(spliced),
        ))
    }

    // A temporary on-air backup must not inherit the primary's capture preset.
    fn capture_mode_owner(&self, params: &StartParams) -> Option<String> {
        let (main, owner) = {
            let rebuild = &self.inner.lock().rebuild;
            (rebuild.layout_primary.clone(), rebuild.mode_owner.clone())
        };
        // The inset covers for the lost main camera of a layout. What is set stays that one's.
        if main.is_some() {
            return main;
        }
        // The original oriented camera already has its own bound preset.
        // A manual pick followed by Apply must resolve the actual on-air input.
        if params.orientation_owner.is_some() {
            return params
                .input_id
                .clone()
                .or_else(|| self.selected_capture_device(params).map(|d| d.id));
        }
        owner.or_else(|| params.input_id.clone())
    }

    fn rebind_after_splice(
        &self,
        params: &StartParams,
        build: &CaptureLegBuild<'_>,
        cameras: &[cerastream_core::sources::DiscoveredDevice],
        lost: &[(String, Option<String>)],
        spliced: SplicedCapture,
    ) -> (CaptureRebindCtx, StreamCameras) {
        let degraded: Vec<_> = spliced
            .causes
            .iter()
            .map(|entry| entry.device.clone())
            .chain(lost.iter().map(|(id, _)| id.clone()))
            .collect();
        CaptureRebindCtx::for_start(
            build.out_caps.to_owned(),
            build.intent,
            build.selected.map(str::to_string),
            build.overrides.clone(),
            build.plan,
            build.video,
            build.input_mode,
            cameras,
            lost,
            self.on_air_request(params.input_id.as_deref()).as_deref(),
            &degraded,
            spliced,
        )
    }

    pub(super) fn build_transcode_session(
        &self,
        params: &StartParams,
        mut resolved: ResolvedEncode,
        gop_probe: (&'static str, Option<u64>),
        transcode_reason: Option<&'static str>,
        composition_selection: Option<CompositionSelection>,
        origin: StartOrigin,
    ) -> Result<Session, EngineError> {
        // Rank against both program axes, even when Start left one at its default.
        if self.inner.lock().rebuild.program_output() {
            resolved.requested.resolution = resolved.overrides.resolution;
            resolved.requested.framerate = Some(resolved.output.framerate);
        }
        let (gop_probe_outcome, gop_probe_ms) = gop_probe;
        let ResolvedEncode {
            profile,
            video,
            output,
            ref requested,
            ref base,
            intent,
            ..
        } = resolved;

        // Resolved encode group (reporter-of-record, Todo 10) computed up front so
        // a network leg's codec resolver can snapshot it; reused verbatim below.
        let encode_codec = video_codec_label(video).to_string();
        let (encode_resolution, encode_framerate) = resolved_encode_wire(output);
        // Session-level incoming-codec slot (active_encode.input_codec): seeded
        // statically for a compressed capture, resolved asynchronously for a
        // network leg, absent for a raw capture.
        let input_codec: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let audio_delay_ms = Arc::new(Mutex::new(initial_audio_delay_ms(params.audio.as_ref())));

        let mut tail = resolved.program_tail(params)?;
        // A bound preview server taps raw video before the program encoder,
        // so its H.264 downscale is independent of the egress codec.
        let size = super::preview_encode::preview_size(params.picture_shape.map(|_| output.size));
        let (preview_publisher, preview_encode) = self.prepare_preview_tail(&mut tail, size)?;
        let bitrate_unit = encoder_bitrate_unit(base);
        let bitrate_property = encoder_bitrate_property(self.plan, video);
        let (realized, pixel_audit) = self.realize_transcode_tail(&tail, profile, video)?;
        let pipeline = realized.pipeline().clone();
        let (encoder, appsink) = realized_program_elements(&realized)?;
        let mut picture = super::launch_watch::Picture::bind(&pipeline, video)?;
        drop(realized);
        let mux = realized_program_mux(&pipeline)?;

        let mut srt = None;
        let out_caps = leg_output_caps(output, self.platform);
        let input_mode = requested_capture_mode(params.input_mode)?;
        let (
            switch,
            composition,
            legs,
            capture_targets,
            cameras,
            rebind,
            initial,
            switch_engine,
            metrics,
        ) = if let (Some(config), Some(selection)) =
            (params.composition.as_ref(), composition_selection)
        {
            let compositor = pipeline.by_name(VIDEO_COMPOSITOR_NAME).ok_or_else(|| {
                EngineError::Internal("realized graph has no video compositor".to_string())
            })?;
            let inputs = self.build_composition_inputs(
                &pipeline, compositor, config, selection, &resolved, input_mode,
            )?;
            *input_codec.lock() = inputs.input_codec;
            (
                None,
                Some(inputs.session),
                inputs.legs,
                inputs.capture_targets,
                inputs.cameras,
                Some(inputs.rebind),
                inputs.active,
                inputs.switch_engine,
                inputs.metrics,
            )
        } else {
            let (switch, caps) = switch_and_caps(&pipeline, &out_caps)?;
            let camera_origin = self.camera_origin(origin, params.input_id.as_deref());
            let mut legs = Vec::new();
            let mut capture_targets = BTreeMap::new();
            let mut record = StreamCameras::default();
            let mut rebind: Option<CaptureRebindCtx> = None;
            if let Some((source_kind, asked)) = network_leg(intent) {
                let net_kind = resolved.network_reader(asked)?;
                let audio_branch = network_embedded_audio_enabled(&net_kind, params.audio.as_ref())
                    .then(|| resolve_network_audio_branch(params.audio.as_ref()));
                let net_active = params
                    .input_id
                    .clone()
                    .unwrap_or_else(|| source_kind.as_str().to_string());
                let codec_cell = NetworkCodecCell::new(
                    Arc::clone(&input_codec),
                    self.bus.get().cloned(),
                    Some(net_active.clone()),
                    params.pipeline.clone(),
                    network_encode(
                        params,
                        net_active,
                        gop_probe,
                        transcode_reason,
                        ActiveEncode::new(
                            encode_codec.clone(),
                            encode_resolution.clone(),
                            encode_framerate,
                        ),
                    ),
                    preview_encode.realized(),
                );
                let (pad, leg) = splice_network_leg(
                    &pipeline,
                    &switch,
                    &mux,
                    source_kind,
                    &net_kind,
                    &caps,
                    legs.len(),
                    audio_branch,
                    Arc::clone(&audio_delay_ms),
                    Some(Arc::new(codec_cell.for_engine(self))),
                    self.plan,
                )?;
                legs.push(passive_leg(source_kind.as_str().to_string(), pad));
                srt = leg;
            } else if !matches!(intent, CaptureIntent::TestPattern) {
                let mut cameras = self.start_cameras(resolved.probed.get());
                let owner = self.capture_mode_owner(params);
                let first = cameras.first().map(|device| device.id.clone());
                let selected = owner.as_deref().or(first.as_deref());
                let picked = params.input_id.as_deref().or(first.as_deref());
                let (lost, devices) =
                    self.split_lost(camera_origin, params.input_id.as_deref(), &mut cameras);
                let build = CaptureLegBuild {
                    out_caps: &out_caps,
                    intent,
                    selected,
                    overrides: requested,
                    plan: self.plan,
                    video,
                    input_mode,
                };
                let spliced = self.splice_capture_legs(
                    camera_origin,
                    &pipeline,
                    &switch,
                    &build,
                    picked,
                    params.input_id.as_deref(),
                    &devices,
                    &mut legs,
                    &mut capture_targets,
                    resolved.capture_release(),
                )?;
                let stands_in = spliced.stands_in.as_ref();
                self.refuse_what_no_camera_has(origin, params, &build, &cameras, &legs, stands_in)?;
                // A rollback restores the stream it replaced and is never refused
                // (`Engine::camera_origin`); like any live rebuild it stands by.
                if params.orientation_owner.is_some() && !self.inner.lock().rebuild.restoring {
                    check_selected_capture(selected, origin, &spliced.causes)?;
                }
                for (id, _) in &lost {
                    capture_targets.insert(id.clone(), CaptureLegTarget::Switch(switch.clone()));
                }
                let (context, built) =
                    self.rebind_after_splice(params, &build, &cameras, &lost, spliced);
                rebind = Some(context);
                record = built;
            }
            let metrics = Arc::new(Mutex::new(SwitchMetrics::default()));
            add_synthetic_legs(
                &pipeline,
                &switch,
                caps,
                self.plan,
                &mut legs,
                &mut picture,
                &metrics,
            )?;
            picture.guard(&switch)?;
            attach_switch_metrics(&switch, &metrics)?;
            let (initial, switch_engine) = initial_selection(
                camera_origin,
                self.on_air_request(params.input_id.as_deref()).as_deref(),
                &switch,
                &legs,
                &record.lost(),
                rebind.as_mut(),
            )?;
            if let Some(ctx) = &rebind {
                *input_codec.lock() = ctx.codecs.get(&initial).cloned();
            }
            (
                Some(switch),
                None,
                legs,
                capture_targets,
                record,
                rebind,
                initial,
                switch_engine,
                metrics,
            )
        };

        let transport = self.make_transport_unconnected()?;
        set_encoder_bitrate(
            &encoder,
            bitrate_property,
            bitrate_unit,
            params.bitrate.max_bitrate,
        )?;
        let liveness = Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, self.now_ms()));
        let reconnect_request = Arc::new(AtomicBool::new(false));
        let spool = self.build_spool()?;
        // ADR-0009 §6.1: initial sizing on the start path, growth on live edits.
        let egress = EgressHandles::for_start(params);
        let produced = Arc::new(AtomicU64::new(0));
        attach_appsink(
            &appsink,
            Arc::clone(&egress.ring),
            Arc::clone(&produced),
            self.origin,
        )?;

        // Connect the preview bus and MSE muxer. The leg stays idle until
        // a WebSocket consumer activates it through LegControl.
        self.attach_built_preview(&pipeline, preview_publisher);

        let audio = self.attach_program_audio(&pipeline, &mux, params, &resolved, origin)?;
        if let Some(srt) = srt.as_mut() {
            super::audio_mix::attach_srt_audio(&pipeline, &mux, params.audio.as_ref(), srt)?;
        }

        preview_encode.report();
        let mut session = Session {
            picture,
            failover_rate_policy: params.failover_rate_policy.unwrap_or_default(),
            automatic_failover: None,
            passthrough_lost: false,
            allocation_router: self.route_allocations(&pipeline, &encoder, &out_caps, size)?,
            pipeline,
            program_sink: appsink,
            mode: SessionMode::transcode(composition.is_some()),
            switch,
            composition,
            native: Default::default(),
            // Seeded against the freshly realized element, so a restart in the
            // PLAYING-to-first-heartbeat window still reads as a rise.
            encoder_health: EncoderHealth::probe(&encoder),
            retime: None,
            duplicated_advanced: false,
            capture_suspension: None,
            encoder: Some(encoder),
            bitrate_unit,
            bitrate_property,
            legs,
            passthrough_camera: None,
            capture_targets,
            transport,
            transport_cfg: self.transport_config(params),
            relay_protocol: self.relay_protocol(),
            reconnect: ReconnectEpisode::default(),
            reconnect_watchdog: Default::default(),
            reconnect_request,
            egress,
            egress_thread: None,
            switch_engine,
            metrics,
            liveness,
            produced,
            origin: self.origin,
            audio: audio.legacy,
            audio_mix: audio.mix,
            mic_release: audio.mic_release,
            launch: audio.launch,
            audio_delay_ms,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            input_codec,
            bounds: Arc::new(LiveBitrateBounds::new(BitrateBounds::new(
                params.bitrate.min_bitrate,
                params.bitrate.max_bitrate,
            ))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active: initial,
            active_profile: params.pipeline.clone(),
            encode_codec,
            picture_shape: params.picture_shape,
            encode_resolution,
            canvas: output.size,
            encode_framerate,
            encode_decoder: None,
            spool,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome,
            transcode_reason,
            gop_probe_ms,
            cameras,
            rebind,
            srt,
            standby_since: None,
            standby_saved_bounds: None,
            preview_encode,
            pixel_audit,
        };
        finish_standby_start(&mut session);
        Ok(session)
    }

    fn route_allocations(
        &self,
        pipeline: &gst::Pipeline,
        encoder: &gst::Element,
        caps: &str,
        preview: (u32, u32),
    ) -> Result<Option<super::allocation_router::AllocationRouter>, EngineError> {
        if !self
            .plan
            .quirk(cerastream_hal::platform::Quirk::AllocationRouter)
            || pipeline.by_name(VIDEO_SWITCH_NAME).is_none()
        {
            return Ok(None);
        }
        let caps = caps
            .parse()
            .map_err(|error| EngineError::Internal(format!("allocation route caps: {error}")))?;
        super::allocation_router::AllocationRouter::install(pipeline, encoder, &caps, preview)
            .map(Some)
            .map_err(|error| EngineError::Internal(error.to_string()))
    }

    /// Resolve and attach the program audio branch into `mux` per the wire
    /// [`AudioPlan`]: `device` pre-flights the configured backend open (an
    /// unavailable target is the
    /// typed `audio-device-unavailable` start failure) then attaches a device⇄
    /// silence switch; `default`/silence attaches a silent track; `none` and
    /// network-embedded attach nothing here. Returns the switched-branch handle
    /// (driven by the actuator thread) and the initial active-leg id.
    #[allow(clippy::type_complexity)]
    #[cfg(test)]
    pub(crate) fn build_program_audio(
        &self,
        pipeline: &gst::Pipeline,
        mux: &gst::Element,
        audio: Option<&AudioConfig>,
        is_network: bool,
        backend: AudioBackend,
        origin: StartOrigin,
    ) -> Result<SingleProgramAudio, EngineError> {
        self.build_single_program_audio(&ProgramAudioBuild {
            pipeline,
            mux,
            audio,
            is_network,
            backend,
            origin,
            bound: None,
            safety: &super::audio::AudioSafety {
                kept: Some(Arc::clone(&self.kept_capture)),
                cancel: None,
            },
        })
    }

    pub(super) fn build_single_program_audio(
        &self,
        build: &ProgramAudioBuild<'_>,
    ) -> Result<SingleProgramAudio, EngineError> {
        let ProgramAudioBuild {
            pipeline,
            mux,
            audio,
            is_network,
            backend,
            origin,
            bound,
            safety,
        } = *build;
        let plan = resolve_audio_plan(
            audio.and_then(|a| a.mode),
            audio.and_then(|a| a.device.as_deref()),
            is_network,
        )
        .map_err(|DeviceModeNeedsDevice| {
            EngineError::ParamsInvalid(
                "audio-device-unavailable: audio.mode=device requires an audio.device".to_string(),
            )
        })?;
        let delay_ms = initial_audio_delay_ms(audio);
        let enc = resolve_network_audio_branch(audio);
        match plan {
            AudioPlan::Disabled | AudioPlan::NetworkEmbedded => Ok((None, None)),
            AudioPlan::Silence => match attach_silence_audio(pipeline, mux, &enc, delay_ms) {
                Ok(()) => Ok((None, Some(AUDIO_SILENCE_LEG_ID.to_string()))),
                Err(e) => {
                    cerastream_core::jlog!(
                        Error,
                        "silence audio branch unavailable, streaming video-only: {e}"
                    );
                    Ok((None, None))
                }
            },
            AudioPlan::Device { device } => {
                safety.admit()?;
                let device_id = audio
                    .and_then(|a| a.device.as_deref())
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or(device.as_str());
                let defer = self.inner.lock().rebuild.device_free;
                if !safety.available(backend, &device, &device) {
                    return Err(audio_device_unavailable(backend, &device));
                }
                let (resolved, factory, initial) = if let Some(bound) = bound {
                    let (resolved, factory, lost) =
                        bound.source(backend, &device, origin, defer)?;
                    (resolved, factory, InitialAudio::decided(lost))
                } else if defer {
                    let factory: Arc<AudioSourceFactory> = Arc::new(realize_audio_source);
                    (
                        ResolvedAudioDevice::new(backend, &device, &device),
                        factory,
                        InitialAudio::Lost,
                    )
                } else {
                    let selected = resolve_selected_audio(backend, &device, &self.device_registry);
                    let missing = selected.is_err()
                        || selected.as_ref().is_ok_and(|(resolved, timeout)| {
                            probe_program_audio(backend, resolved.target(), Some(*timeout), safety)
                                .is_err()
                        });
                    safety.admit()?;
                    let initial = if missing {
                        if !safety.allows_silence(
                            origin,
                            backend,
                            selected.as_ref().map_or(&device, |(d, _)| d.target()),
                        ) {
                            return Err(audio_device_unavailable(backend, &device));
                        }
                        InitialAudio::Lost
                    } else if origin == StartOrigin::Internal && self.inner.lock().rebuild.restoring
                    {
                        InitialAudio::Rollback
                    } else {
                        InitialAudio::Required
                    };
                    let resolved = selected
                        .map(|(resolved, _)| resolved)
                        .unwrap_or_else(|_| ResolvedAudioDevice::new(backend, &device, &device));
                    let factory: Arc<AudioSourceFactory> = Arc::new(realize_audio_source);
                    (resolved, factory, initial)
                };
                let branch = attach_device_audio_initial(
                    pipeline,
                    mux,
                    DeviceAudioAttach {
                        device_id,
                        device: &resolved.with_safety(safety.clone()),
                        branch: &enc,
                        delay_ms,
                    },
                    factory,
                    initial,
                )?;
                let active = branch.active_id();
                Ok((Some(Arc::new(Mutex::new(branch))), Some(active)))
            }
        }
    }
}
