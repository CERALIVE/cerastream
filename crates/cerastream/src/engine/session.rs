//! Session lifecycle concern extracted from the engine facade (E4, no behavior
//! change).
//!
//! Owns the `start`/`stop` lifecycle bodies (the facade's trait methods delegate
//! here) and the whole session-build path — passthrough-vs-transcode resolution,
//! the transcode/passthrough graph assembly, the program-audio branch, and the
//! per-session control-thread spawn. As a child module it reaches the engine's
//! private session state and the graph-wiring helpers that stay in `engine.rs`.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI32};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_bitrate::BalancerRunner;
use cerastream_core::graph::{
    self, config_mapping, AudioCodec, EncodeSpec, GraphSpec, Overrides, PlatformProfile,
    RealizedGraph, SourceKind, VideoCodec,
};
use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
use cerastream_core::preview::{splice_preview, PreviewLeg, PreviewLegSpec};
use cerastream_core::sources::{DiscoveredDevice, InputKind, SourceSpec};
use cerastream_core::switching::{SwitchEngine, SwitchPolicy};
use cerastream_hal::{BitrateUnit, HardwareKind};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{ActiveEncode, Event};
use cerastream_ipc::messages::{
    clamp_audio_delay_ms_signed, AudioConfig, BalancerAlgorithm, StartParams, StartResult,
    StopParams, StopResult, StreamState, VideoPassthrough,
};
use cerastream_transport::reconnect::ReconnectController;
use cerastream_transport::PAYLOAD_FULL;

use crate::audio::{resolve_audio_plan, AudioPlan, DeviceModeNeedsDevice};
use crate::spool::{DiskSpool, SpoolBudget};

use super::preview::{attach_preview_publisher, CaptureLeaseError};
#[cfg(test)]
use super::SessionFactory;
use super::{
    attach_appsink, attach_device_audio, attach_silence_audio, attach_switch_metrics,
    audio_actuator_loop, bitrate_config, bitrate_loop, build_encode_tail_spec, build_leg, bus_loop,
    capture_input_codec_token, capture_intent_from_pipeline, capture_video_devices,
    decide_passthrough, encoder_bitrate_property, encoder_bitrate_unit, kbps_to_bps_i32,
    leg_output_caps, map_graph_error, network_embedded_audio_enabled, network_leg,
    platform_profile, probe_alsa_open, probe_gop, resolve_input_kind, resolve_network_audio_branch,
    resolve_video_codec, resolved_encode_wire, set_encoder_bitrate, splice_capture_leg,
    splice_network_leg, static_passthrough_eligibility, streaming_status, teardown_off_worker,
    video_codec_label, CaptureIntent, CaptureLegBuild, Engine, GopProbe, Leg, NetworkCodecCell,
    PassthroughDecision, ProgramAudioBranch, Session, SessionMode, SwitchMetrics,
    AUDIO_SILENCE_LEG_ID, LEG_A, LEG_B, VIDEO_SWITCH_NAME,
};

// === FREE ITEMS ===
/// Resolve wire resolution/framerate overrides into the graph's [`Overrides`]
/// through the single [`config_mapping`] conversion site, surfacing an
/// unrealizable value as [`EngineError::ParamsInvalid`].
pub(crate) fn resolve_overrides(params: &StartParams) -> Result<Overrides, EngineError> {
    let resolution = match params.resolution.as_deref() {
        Some(wire) => Some(config_mapping::resolution_from_wire(wire).map_err(map_params_invalid)?),
        None => None,
    };
    let framerate = match params.framerate {
        Some(fps) => Some(config_mapping::framerate_from_wire(fps).map_err(map_params_invalid)?),
        None => None,
    };
    Ok(Overrides {
        resolution,
        framerate,
        ..Default::default()
    })
}

fn map_params_invalid(err: config_mapping::ParamsInvalid) -> EngineError {
    EngineError::ParamsInvalid(err.to_string())
}

/// The resolved encode inputs for a `start` request: the platform profile, the
/// graph video codec, the wire-derived overrides, and the graph builder's
/// validated test-pattern spec (the encoder authority `build_session` splices its
/// switch legs onto). Pure — no GStreamer — so the field→encoder resolution is
/// unit-testable without hardware.
#[derive(Debug)]
pub(crate) struct ResolvedEncode {
    pub(crate) profile: PlatformProfile,
    pub(crate) video: VideoCodec,
    pub(crate) overrides: Overrides,
    pub(crate) base: GraphSpec,
    intent: CaptureIntent,
}

/// Resolve the field-driven encode graph for a `start` request: reverse-map the
/// pipeline id (typed-reject a garbage id), resolve the codec (explicit or
/// platform default) and the resolution/framerate overrides, then build the
/// graph spec — which validates the `(platform, codec)` path (Generic + H.265 is
/// a typed reject). This todo realizes only the test-pattern legs; Todo 8
/// branches recognized real sources.
pub(crate) fn resolve_session_encode(
    platform: HardwareKind,
    params: &StartParams,
) -> Result<ResolvedEncode, EngineError> {
    let profile = platform_profile(platform);
    let intent = capture_intent_from_pipeline(&params.pipeline)?;
    let video = resolve_video_codec(params.codec, profile);
    let overrides = resolve_overrides(params)?;
    let base = graph::build(
        profile,
        SourceKind::TestPattern,
        EncodeSpec::new(video, AudioCodec::Aac),
        &overrides,
    )
    .map_err(|e| map_graph_error(e, profile, video))?;
    Ok(ResolvedEncode {
        profile,
        video,
        overrides,
        base,
        intent,
    })
}

// === IMPL ENGINE (methods) ===
impl Engine {
    /// The session-build seam `start` goes through. In production it is exactly
    /// `build_session`; under test it can be swapped for a hook that sleeps and
    /// returns a fake session, to exercise the lifecycle race deterministically.
    fn make_session(&self, params: &StartParams) -> Result<Session, EngineError> {
        #[cfg(test)]
        {
            let factory = self.test_session_factory.lock().clone();
            if let Some(factory) = factory {
                return factory();
            }
        }
        self.build_session(params)
    }

    #[cfg(test)]
    pub(crate) fn set_test_session_factory(&self, factory: Arc<SessionFactory>) {
        *self.test_session_factory.lock() = Some(factory);
    }

    /// Build the live session, choosing a same-codec PASSTHROUGH graph or today's
    /// transcode graph per the layer-C decision (mode × adaptive × static gates ×
    /// GOP preflight). A `force`-ineligible request is a typed start failure.
    fn build_session(&self, params: &StartParams) -> Result<Session, EngineError> {
        let resolved = resolve_session_encode(self.platform, params)?;
        match self.resolve_passthrough_decision(params, &resolved)? {
            PassthroughDecision::Passthrough { kind, gop_probe_ms } => {
                self.build_passthrough_session(params, &resolved, kind, gop_probe_ms)
            }
            PassthroughDecision::Transcode {
                gop_probe_outcome,
                gop_probe_ms,
                log_reason,
            } => {
                if log_reason != "passthrough-off" {
                    eprintln!("video passthrough resolved to transcode: {log_reason}");
                }
                self.build_transcode_session(params, resolved, gop_probe_outcome, gop_probe_ms)
            }
        }
    }

    /// Resolve whether this `start` builds a passthrough or transcode session (layer
    /// C). Resolves the active capture device + codec-matched kind, applies the
    /// static gates, then the mode × adaptive × GOP-probe matrix. A `force`
    /// ineligibility is surfaced as a typed `params.invalid` naming the reason.
    fn resolve_passthrough_decision(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
    ) -> Result<PassthroughDecision, EngineError> {
        let mode = params.video_passthrough.unwrap_or_default();
        if mode == VideoPassthrough::Off {
            return Ok(PassthroughDecision::Transcode {
                gop_probe_outcome: "skipped",
                gop_probe_ms: None,
                log_reason: "passthrough-off",
            });
        }
        let overlay = resolved.overrides.bitrate_overlay.unwrap_or(true);
        let active = self.resolve_active_capture(params, resolved);
        let static_result = static_passthrough_eligibility(
            active.as_ref().map(|(_, k)| k),
            active.as_ref().map(|(d, _)| d),
            resolved.video,
            overlay,
            &resolved.overrides,
        );
        let adaptive_active = params.bitrate.balancer != BalancerAlgorithm::Fixed;
        let probe_kind = static_result.as_ref().ok().cloned();
        decide_passthrough(mode, adaptive_active, static_result, || match &probe_kind {
            Some(kind) => probe_gop(kind),
            None => GopProbe::Unknown { duration_ms: 0 },
        })
        .map_err(|reason| {
            EngineError::ParamsInvalid(format!(
                "video_passthrough=force is not eligible: {}",
                reason.reason()
            ))
        })
    }

    /// Resolve the active capture device and its codec-matched [`InputKind`] (layer
    /// A) for a capture `start`: the caller's `input_id`, else the first discovered
    /// device. `None` for a test-pattern / network intent, an empty registry, or a
    /// device whose kind cannot be resolved (never a passthrough candidate).
    fn resolve_active_capture(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
    ) -> Option<(DiscoveredDevice, InputKind)> {
        if matches!(resolved.intent, CaptureIntent::TestPattern)
            || network_leg(resolved.intent).is_some()
        {
            return None;
        }
        let devices = capture_video_devices(&self.device_registry_guard());
        let selected = params.input_id.as_deref();
        let device = selected
            .and_then(|id| devices.iter().find(|d| d.id == id))
            .or_else(|| devices.first())?
            .clone();
        let kind = resolve_input_kind(
            resolved.intent,
            &device,
            &resolved.overrides,
            resolved.video,
        )
        .ok()?;
        Some((device, kind))
    }

    fn build_transcode_session(
        &self,
        params: &StartParams,
        resolved: ResolvedEncode,
        gop_probe_outcome: &'static str,
        gop_probe_ms: Option<u64>,
    ) -> Result<Session, EngineError> {
        let ResolvedEncode {
            profile,
            video,
            overrides,
            base,
            intent,
        } = resolved;

        // Resolved encode group (reporter-of-record, Todo 10) computed up front so
        // a network leg's codec resolver can snapshot it; reused verbatim below.
        let encode_codec = video_codec_label(video).to_string();
        let (encode_resolution, encode_framerate) = resolved_encode_wire(&overrides);
        // Session-level incoming-codec slot (active_encode.input_codec): seeded
        // statically for a compressed capture, resolved asynchronously for a
        // network leg, absent for a raw capture.
        let input_codec: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // The graph builder produces no multi-leg fallbackswitch, so the engine
        // realizes the field-driven encode tail and splices the switch legs on.
        let mut tail = build_encode_tail_spec(&base, video)?;
        // Splice the on-demand preview tap ONLY when a preview server is bound
        // (`run.rs` set the publisher). The tap is a fixed-H.264 640x360 downscale
        // off the raw video feeding the program encoder — independent of the egress
        // `video` codec (Gap 12). Splice can only fail without a program encoder,
        // which the tail always has, so a failure is a real internal error.
        let preview_publisher = self.preview_publisher.get().cloned();
        if preview_publisher.is_some() {
            splice_preview(&mut tail, &PreviewLegSpec::default())
                .map_err(|e| EngineError::Internal(format!("preview leg splice: {e}")))?;
        }
        let bitrate_unit = encoder_bitrate_unit(&base);
        let bitrate_property = encoder_bitrate_property(self.platform, video);
        let realized =
            RealizedGraph::realize(&tail).map_err(|e| map_graph_error(e, profile, video))?;
        let pipeline = realized.pipeline().clone();
        let encoder = realized
            .encoder()
            .ok_or_else(|| EngineError::Internal("realized graph has no encoder".to_string()))?
            .element()
            .clone();
        let appsink = realized
            .program_sink()
            .ok_or_else(|| EngineError::Internal("realized graph has no program sink".to_string()))?
            .element()
            .clone();
        drop(realized);
        let switch = pipeline.by_name(VIDEO_SWITCH_NAME).ok_or_else(|| {
            EngineError::Internal("realized graph has no video switch".to_string())
        })?;
        let mux = pipeline.by_name("mux").ok_or_else(|| {
            EngineError::Internal("realized graph has no program mux".to_string())
        })?;

        let out_caps = leg_output_caps(&overrides);
        let caps = gst::Caps::from_str(&out_caps)
            .map_err(|e| EngineError::Internal(format!("output caps: {e}")))?;

        let mut legs = Vec::new();
        // A network ingest source (rtmp/srt) is one dynamic-pad leg spliced onto the
        // same fallbackswitch; in embedded-audio mode its demuxed audio also feeds
        // the program mux (Todo 21). A splice failure (missing plugin) degrades to
        // the test-pattern fallback — start never fails on a best-effort leg.
        if let Some((source_kind, net_kind)) = network_leg(intent) {
            let audio_branch = network_embedded_audio_enabled(&net_kind, params.audio.as_ref())
                .then(|| resolve_network_audio_branch(params.audio.as_ref()));
            // The network leg's incoming codec is unknown until the demux exposes
            // its first pad (after the publisher connects); the cell records it and
            // self-repairs the initial status with ONE fresh publish.
            let net_active = params
                .input_id
                .clone()
                .unwrap_or_else(|| source_kind.as_str().to_string());
            let codec_cell = Arc::new(NetworkCodecCell::new(
                Arc::clone(&input_codec),
                self.bus.get().cloned(),
                Some(net_active.clone()),
                params.pipeline.clone(),
                ActiveEncode {
                    codec: encode_codec.clone(),
                    resolution: encode_resolution.clone(),
                    framerate: encode_framerate,
                    active_input: Some(net_active),
                    decoder: None,
                    input_codec: None,
                    passthrough: Some(false),
                    gop_probe_outcome: Some(gop_probe_outcome.to_string()),
                    gop_probe_ms,
                    frames_emitted: None,
                    pipeline_playing: None,
                },
            ));
            match splice_network_leg(
                &pipeline,
                &switch,
                &mux,
                &net_kind,
                &caps,
                legs.len(),
                audio_branch,
                Some(codec_cell),
            ) {
                Ok(pad) => legs.push(Leg {
                    id: source_kind.as_str().to_string(),
                    sink_pad: pad,
                }),
                Err(e) => eprintln!(
                    "network ingest '{}' unavailable, skipping: {e}",
                    source_kind.as_str()
                ),
            }
        } else if !matches!(intent, CaptureIntent::TestPattern) {
            // Real capture legs — one per discovered video device — spliced onto the
            // same fallbackswitch, so every `list-devices` id is a valid switch-input
            // target (single id namespace). A test-pattern intent (or a device-less
            // host) builds none, so the CI path stays exactly the two test legs.
            let devices = capture_video_devices(&self.device_registry_guard());
            let selected = params.input_id.as_deref();
            let build = CaptureLegBuild {
                out_caps: &out_caps,
                intent,
                overrides: &overrides,
                platform: self.platform,
                video,
            };
            for device in &devices {
                match splice_capture_leg(&pipeline, &switch, &build, device, legs.len()) {
                    Ok(pad) => legs.push(Leg {
                        id: device.id.clone(),
                        sink_pad: pad,
                    }),
                    Err(e) if selected == Some(device.id.as_str()) => return Err(e),
                    Err(e) => {
                        eprintln!("capture device '{}' unavailable, skipping: {e}", device.id)
                    }
                }
            }
            // Seed the incoming codec for a compressed capture (static mapping); a
            // raw capture leaves it absent. The active device is the caller's
            // selection, else the first discovered device (the default active leg).
            let active_device = selected
                .and_then(|id| devices.iter().find(|d| d.id == id))
                .or_else(|| devices.first());
            if let Some(device) = active_device {
                if let Ok(kind) = resolve_input_kind(intent, device, &overrides, video) {
                    *input_codec.lock() = capture_input_codec_token(&kind);
                }
            }
        }
        // Test-pattern fallback legs (always present behind the same switch).
        for (id, pattern) in [LEG_A, LEG_B] {
            let pad = build_leg(&pipeline, &switch, &caps, legs.len(), pattern)?;
            legs.push(Leg {
                id: id.to_string(),
                sink_pad: pad,
            });
        }

        let metrics = Arc::new(Mutex::new(SwitchMetrics::default()));
        attach_switch_metrics(&switch, &metrics)?;

        let initial = params.input_id.clone().unwrap_or_else(|| {
            legs.first()
                .map(|l| l.id.clone())
                .unwrap_or_else(|| LEG_A.0.to_string())
        });
        let initial_pad = legs
            .iter()
            .find(|l| l.id == initial)
            .map(|l| &l.sink_pad)
            .ok_or_else(|| EngineError::DeviceNotFound(initial.clone()))?;
        switch.set_property("active-pad", initial_pad);

        let mut switch_engine = SwitchEngine::new(SwitchPolicy::default());
        for leg in &legs {
            switch_engine
                .add_source(&leg.id)
                .and_then(|_| switch_engine.pre_rolled(&leg.id))
                .map_err(|e| EngineError::Internal(format!("switch engine setup: {e}")))?;
        }
        switch_engine
            .switch_to(&initial)
            .map_err(|e| EngineError::Internal(format!("initial switch: {e}")))?;

        let transport = self.make_transport_unconnected()?;
        let transport_cfg = self.transport_config(params);
        set_encoder_bitrate(
            &encoder,
            bitrate_property,
            bitrate_unit,
            params.bitrate.max_bitrate,
        );
        let liveness = Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, self.now_ms()));
        let reconnect_request = Arc::new(AtomicBool::new(false));
        let spool = self.build_spool()?;
        attach_appsink(
            &appsink,
            &transport,
            Arc::clone(&liveness),
            Arc::clone(&reconnect_request),
            self.origin,
            spool.clone(),
        )?;

        // Recover the spliced preview leg (if the tee splice ran), pump its appsink
        // onto the preview bus, and install it into the shared activation handle.
        // It stays idle (encoder below PLAYING, zero cost) until a WS consumer
        // connects — the server flips `LegControl` then.
        if let Some(publisher) = preview_publisher {
            if let Some(leg) = PreviewLeg::from_pipeline(&pipeline) {
                attach_preview_publisher(leg.sink(), publisher, None);
                self.preview_leg.install(leg);
            }
        }

        let is_network = network_leg(intent).is_some();
        let (audio, active_audio) =
            self.build_program_audio(&pipeline, &mux, params.audio.as_ref(), is_network)?;

        Ok(Session {
            pipeline,
            mode: SessionMode::Transcode,
            switch: Some(switch),
            encoder: Some(encoder),
            bitrate_unit,
            bitrate_property,
            legs,
            transport,
            transport_cfg,
            reconnect: ReconnectController::with_defaults(),
            reconnect_request,
            switch_engine,
            metrics,
            liveness,
            audio,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            active_audio,
            input_codec,
            min_kbps: params.bitrate.min_bitrate,
            max_bps: Arc::new(AtomicI32::new(kbps_to_bps_i32(params.bitrate.max_bitrate))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active: initial,
            active_profile: params.pipeline.clone(),
            encode_codec,
            encode_resolution,
            encode_framerate,
            encode_decoder: None,
            spool,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome,
            gop_probe_ms,
        })
    }

    /// Build a same-codec PASSTHROUGH session: the compressed capture muxed straight
    /// into the program with NO decoder, NO encoder, NO fallbackswitch, and NO
    /// test-pattern fallback leg. The adaptive-bitrate thread is never started (the
    /// bus watch still is — see [`Self::spawn_threads`]); a source failure surfaces
    /// as a typed session error, never a silent pattern switch. Streaming preview is
    /// unavailable here (no encoder to tap) — the preview server reports
    /// `passthrough-active`.
    fn build_passthrough_session(
        &self,
        params: &StartParams,
        resolved: &ResolvedEncode,
        kind: InputKind,
        gop_probe_ms: u64,
    ) -> Result<Session, EngineError> {
        let video = resolved.video;
        let (encode_resolution, encode_framerate) = resolved_encode_wire(&resolved.overrides);
        let encode_codec = video_codec_label(video).to_string();
        let input_token = capture_input_codec_token(&kind);

        let source = SourceSpec::build(kind.clone());
        let spec = graph::build_passthrough(&source).ok_or_else(|| {
            EngineError::Internal(format!(
                "passthrough graph builder rejected {} (not a compressed capture)",
                kind.tag()
            ))
        })?;
        let realized = RealizedGraph::realize(&spec)
            .map_err(|e| map_graph_error(e, resolved.profile, video))?;
        let pipeline = realized.pipeline().clone();
        let appsink = realized
            .program_sink()
            .ok_or_else(|| {
                EngineError::Internal("passthrough graph has no program sink".to_string())
            })?
            .element()
            .clone();
        drop(realized);

        // The single passthrough source IS the (only) leg; its id is the applied
        // device id, so `active_encode.active_input` and `list-devices` agree.
        let active = params
            .input_id
            .clone()
            .unwrap_or_else(|| SourceKind::LibuvcH264.as_str().to_string());

        let transport = self.make_transport_unconnected()?;
        let transport_cfg = self.transport_config(params);
        let liveness = Arc::new(FrameLiveness::new(DEFAULT_STALL_MS, self.now_ms()));
        let reconnect_request = Arc::new(AtomicBool::new(false));
        let spool = self.build_spool()?;
        attach_appsink(
            &appsink,
            &transport,
            Arc::clone(&liveness),
            Arc::clone(&reconnect_request),
            self.origin,
            spool.clone(),
        )?;

        // No preview leg is spliced (there is no encoder to tap): mark the shared
        // preview director so the WS server reports `passthrough-active`.
        self.preview_leg.enter_passthrough();

        // The passthrough graph muxes parse-only video + encoded audio together;
        // the selected ALSA/silence branch feeds the same program `mpegtsmux`, so
        // audio survives a same-codec passthrough exactly as it does a transcode.
        let mux = pipeline.by_name("mux").ok_or_else(|| {
            EngineError::Internal("passthrough graph has no program mux".to_string())
        })?;
        let (audio, active_audio) =
            self.build_program_audio(&pipeline, &mux, params.audio.as_ref(), false)?;

        Ok(Session {
            pipeline,
            mode: SessionMode::Passthrough,
            switch: None,
            encoder: None,
            bitrate_unit: BitrateUnit::BitsPerSecond,
            bitrate_property: "bitrate",
            legs: Vec::new(),
            transport,
            transport_cfg,
            reconnect: ReconnectController::with_defaults(),
            reconnect_request,
            switch_engine: SwitchEngine::new(SwitchPolicy::default()),
            metrics: Arc::new(Mutex::new(SwitchMetrics::default())),
            liveness,
            audio,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            active_audio,
            input_codec: Arc::new(Mutex::new(input_token.clone())),
            min_kbps: params.bitrate.min_bitrate,
            max_bps: Arc::new(AtomicI32::new(kbps_to_bps_i32(params.bitrate.max_bitrate))),
            bitrate_stop: Arc::new(AtomicBool::new(false)),
            bitrate_thread: None,
            bus_stop: Arc::new(AtomicBool::new(false)),
            bus_thread: None,
            session_id: String::new(),
            active,
            active_profile: params.pipeline.clone(),
            encode_codec,
            encode_resolution,
            encode_framerate,
            encode_decoder: None,
            spool,
            draining: false,
            drain_first_packet: false,
            gop_probe_outcome: "eligible",
            gop_probe_ms: Some(gop_probe_ms),
        })
    }

    /// Resolve and attach the program audio branch into `mux` per the wire
    /// [`AudioPlan`]: `device` pre-flights the ALSA open (a busy device is the
    /// typed `audio-device-unavailable` start failure) then attaches a device⇄
    /// silence switch; `default`/silence attaches a silent track; `none` and
    /// network-embedded attach nothing here. Returns the switched-branch handle
    /// (driven by the actuator thread) and the initial active-leg id.
    #[allow(clippy::type_complexity)]
    fn build_program_audio(
        &self,
        pipeline: &gst::Pipeline,
        mux: &gst::Element,
        audio: Option<&AudioConfig>,
        is_network: bool,
    ) -> Result<(Option<Arc<Mutex<ProgramAudioBranch>>>, Option<String>), EngineError> {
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
        let delay_ms = clamp_audio_delay_ms_signed(audio.and_then(|a| a.delay_ms).unwrap_or(0));
        let enc = resolve_network_audio_branch(audio);
        match plan {
            AudioPlan::Disabled | AudioPlan::NetworkEmbedded => Ok((None, None)),
            AudioPlan::Silence => match attach_silence_audio(pipeline, mux, &enc, delay_ms) {
                Ok(()) => Ok((None, Some(AUDIO_SILENCE_LEG_ID.to_string()))),
                Err(e) => {
                    eprintln!("silence audio branch unavailable, streaming video-only: {e}");
                    Ok((None, None))
                }
            },
            AudioPlan::Device { device } => {
                probe_alsa_open(&device, Duration::from_secs(2))?;
                let device_id = audio
                    .and_then(|a| a.device.as_deref())
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or(device.as_str())
                    .to_string();
                let branch =
                    attach_device_audio(pipeline, mux, &device_id, &device, &enc, delay_ms)?;
                let active = branch.active_id();
                Ok((Some(Arc::new(Mutex::new(branch))), Some(active)))
            }
        }
    }

    /// Build the egress spool ring when `[spool] enabled`; otherwise `None` so the
    /// live path is byte-identical to a build without the spool (Task 29). Opening
    /// it creates the segment dir on `/data` and clears any crashed-session
    /// leftovers — a flag-OFF engine never touches the disk.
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

    /// Start the per-session control threads. The BUS watch (error propagation +
    /// EOS handling) always starts; the adaptive-bitrate thread starts ONLY for a
    /// transcode session — a passthrough graph has no encoder to drive, so the loop
    /// would have nothing to adapt and the plan splits the two startups apart.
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
            let stop = Arc::clone(&session.bus_stop);
            session.bus_thread = Some(thread::spawn(move || {
                bus_loop(gst_bus, bus, stop);
            }));
        }

        if let Some(branch) = session.audio.clone() {
            let stop = Arc::clone(&session.audio_stop);
            session.audio_thread = Some(thread::spawn(move || {
                audio_actuator_loop(branch, stop);
            }));
        }
    }

    pub(crate) async fn start_impl(&self, params: StartParams) -> Result<StartResult, EngineError> {
        // Serialize against stop()/shutdown() for this whole call so neither the
        // build nor the offloaded connect/play can interleave with a teardown
        // (C2/C4). Held until start returns; legal across the spawn_blocking awaits
        // below because it is a tokio (not std) guard.
        let _lifecycle = self.lifecycle.lock().await;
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

        self.spawn_threads(&mut session, algo);

        let active = session.active.clone();
        let active_profile = session.active_profile.clone();
        let active_encode = session.active_encode();
        let session_id;
        {
            let mut inner = self.inner.lock();
            inner.counter += 1;
            session_id = format!("cs-{}", inner.counter);
            session.session_id = session_id.clone();
            inner.session = Some(session);
            inner.state = StreamState::Streaming;
        }

        self.publish(streaming_status(
            Some(active),
            active_profile,
            active_encode,
        ));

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
        // start's session (C2). Held until stop returns.
        let _lifecycle = self.lifecycle.lock().await;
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
            inner.session.take()
        };
        if let Some(session) = session {
            teardown_off_worker(session).await;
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
}
