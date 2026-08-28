//! Program audio branch (device<->silence switch), audio-leg assembly, and the
//! health actuator loop, extracted from the engine facade (E5, no behavior change).
//!
//! The device-open pre-flight — the bounded ALSA probe and the typed
//! `audio-device-unavailable:` failure it produces — lives in [`preflight`]: it runs
//! before any program pipeline exists and shares no state with the three concerns
//! above, so it is re-exported here rather than written here.

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::config::AudioBackend;
use cerastream_core::graph::{properties::apply_properties, AudioCodec, ElementSpec};
use cerastream_core::sources::{spec::audio_capture_source, AlsaPcmSpec, DeviceRegistry};
use cerastream_core::switching::{DEFAULT_AUDIO_CAPS, DEFAULT_FAILOVER_TIMEOUT_MS};
use cerastream_ipc::error::EngineError;

use crate::audio::{AudioAction, AudioActuator, AudioLeg};

mod preflight;

use super::encode::{link, make, make_from_spec, set_audio_delay_signed};
use super::network::NetworkAudioBranch;
use super::{AUDIO_DELAY_ELEMENT, PROGRAM_LEVEL_ELEMENT, PROGRAM_LEVEL_INTERVAL_NS};

pub(crate) use preflight::{audio_device_unavailable, probe_audio_open};

/// Switch-pad id of the silence companion leg (`switch-audio` targets it, and the
/// actuator names it on failover).
pub(crate) const AUDIO_SILENCE_LEG_ID: &str = "silence";

const OPAQUE_REBUILD_LOG_INTERVAL: Duration = Duration::from_secs(30);

type AudioSourceFactory = dyn Fn(&ElementSpec) -> Result<gst::Element, EngineError> + Send + Sync;

struct DeviceAudioAttach<'a> {
    device_id: &'a str,
    device: &'a ResolvedAudioDevice,
    branch: &'a NetworkAudioBranch,
    delay_ms: i32,
}

/// One persisted selection resolved onto the backend target used for this open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedAudioDevice {
    backend: AudioBackend,
    selection: String,
    target: String,
}

impl ResolvedAudioDevice {
    pub(crate) fn new(backend: AudioBackend, selection: &str, target: &str) -> Self {
        Self {
            backend,
            selection: selection.to_string(),
            target: target.to_string(),
        }
    }

    fn backend(&self) -> AudioBackend {
        self.backend
    }

    pub(crate) fn selection(&self) -> &str {
        &self.selection
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }
}

/// Resolve the unchanged config selection to the backend's live capture target.
///
/// PipeWire must find the named card in the registry; an unknown explicit card is
/// a typed failure and never falls through to another enumerated microphone.
pub(crate) fn resolve_audio_device(
    backend: AudioBackend,
    selection: &str,
    registry: &DeviceRegistry,
) -> Result<ResolvedAudioDevice, EngineError> {
    let target = match backend {
        AudioBackend::Alsa => selection.to_string(),
        AudioBackend::Pipewire => registry
            .pipewire_target(selection)
            .ok_or_else(|| audio_device_unavailable(backend, selection))?,
    };
    Ok(ResolvedAudioDevice::new(backend, selection, &target))
}

fn realize_audio_source(spec: &ElementSpec) -> Result<gst::Element, EngineError> {
    let source = make_from_spec(spec)?;
    apply_properties(&source, spec).map_err(|error| {
        EngineError::Internal(format!("configure program audio source: {error}"))
    })?;
    Ok(source)
}

fn program_audio_source_spec(backend: AudioBackend, selection: &str) -> ElementSpec {
    audio_capture_source(backend, selection)
}

#[derive(Default)]
struct FailureLogLimiter {
    last: Option<Instant>,
}

impl FailureLogLimiter {
    fn should_emit(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < OPAQUE_REBUILD_LOG_INTERVAL)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// A device⇄silence audio `fallbackswitch` branch owned by the PROGRAM pipeline
/// and feeding an `mpegtsmux` request pad. The health actuator reads the device
/// leg's `is-healthy`, drives `active-pad`, and rebuilds the selected backend
/// source in place on a starve.
pub(crate) struct ProgramAudioBranch {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    device_id: String,
    device: String,
    device_pad: gst::Pad,
    silence_pad: gst::Pad,
    device_head: gst::Element,
    source_spec: ElementSpec,
    source: gst::Element,
    source_factory: Arc<AudioSourceFactory>,
    active: AudioLeg,
    rebuild_failure_log: Option<FailureLogLimiter>,
}

impl ProgramAudioBranch {
    /// The `fallbackswitch` verdict for the device leg — the actuator's health
    /// input.
    fn device_healthy(&self) -> bool {
        self.device_pad.property::<bool>("is-healthy")
    }

    /// Point `active-pad` at `leg` and record it (so reporting/`switch-audio`
    /// agree with the actuator).
    fn select(&mut self, leg: AudioLeg) {
        let pad = match leg {
            AudioLeg::Device => &self.device_pad,
            AudioLeg::Silence => &self.silence_pad,
        };
        self.switch.set_property("active-pad", pad);
        self.active = leg;
    }

    /// The operator device selection this branch opened (`hw:CARD=…`).
    pub(crate) fn device(&self) -> &str {
        &self.device
    }

    /// The wire id of the currently active leg (device id or `silence`).
    pub(crate) fn active_id(&self) -> String {
        match self.active {
            AudioLeg::Device => self.device_id.clone(),
            AudioLeg::Silence => AUDIO_SILENCE_LEG_ID.to_string(),
        }
    }

    /// Manually point the switch at a leg named by `id` (the device id or
    /// `silence`) — the `switch-audio` path.
    pub(crate) fn set_active_by_id(&mut self, id: &str) -> Result<String, EngineError> {
        let leg = if id == self.device_id {
            AudioLeg::Device
        } else if id == AUDIO_SILENCE_LEG_ID {
            AudioLeg::Silence
        } else {
            return Err(EngineError::AudioDeviceNotFound(id.to_string()));
        };
        self.select(leg);
        Ok(self.active_id())
    }

    /// Recreate the backend source, re-link it into the leg head, and sync its
    /// state — the explicit recovery a starved/errored source cannot do itself.
    fn rebuild(&mut self) -> Result<(), EngineError> {
        let _ = self.source.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&self.source);
        let src = (self.source_factory)(&self.source_spec)?;
        self.pipeline
            .add(&src)
            .map_err(|e| EngineError::Internal(format!("re-add audio source: {e}")))?;
        link(&src, &self.device_head)?;
        src.sync_state_with_parent()
            .map_err(|e| EngineError::Internal(format!("sync rebuilt audio source: {e}")))?;
        self.source = src;
        Ok(())
    }

    fn report_rebuild_failure(&mut self, error: &EngineError, now: Instant) {
        let emit = self
            .rebuild_failure_log
            .as_mut()
            .is_none_or(|limiter| limiter.should_emit(now));
        if emit {
            eprintln!("audio device rebuild failed: {error}");
        }
    }
}

/// Resolve the wire audio-codec id onto the graph `AudioCodec`. An unknown id
/// falls back to AAC (audio is best-effort — it never fails `start`) with a log,
/// per the same "audio plugin absence must not fail start" rule.
pub(crate) fn resolve_audio_codec(codec: Option<&str>) -> AudioCodec {
    match codec.map(|c| c.trim().to_ascii_lowercase()).as_deref() {
        Some("opus") => AudioCodec::Opus,
        None | Some("aac") => AudioCodec::Aac,
        Some(other) => {
            eprintln!("unknown audio codec {other:?}; falling back to AAC");
            AudioCodec::Aac
        }
    }
}

/// Build a normalized audio leg head (`audioconvert → audioresample →
/// capsfilter(S16LE/48k/stereo) → queue`) into `pipeline`, link its queue src into
/// a fresh `switch` sink pad at `priority`, and return the (head sink element,
/// switch sink pad).
pub(crate) fn build_audio_leg_chain(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    priority: u32,
) -> Result<(gst::Element, gst::Pad), EngineError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter.set_property("caps", &caps);
    let queue = make("queue")?;
    for e in [&convert, &resample, &capsfilter, &queue] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add audio leg element: {err}")))?;
    }
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("fallbackswitch denied an audio sink pad".into()))?;
    sink_pad.set_property("priority", priority);
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio leg queue has no src pad".into()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link audio leg into switch: {e}")))?;
    Ok((convert, sink_pad))
}

/// Build the shared audio tail `queue → level → a_delay(identity) → encoder →
/// parser → mpegtsmux.sink_%d` from `head` into `mux` using PRE-MADE
/// `encoder`/`parser` (so a missing factory fails before the pipeline is mutated),
/// returning the mux request pad. The `a_delay` identity keeps
/// [`set_audio_delay`]/[`set_audio_delay_signed`] functional on the program
/// pipeline.
///
/// The `level` element is the ACTIVE-state meter source ADR-0007 §4 routes
/// (`Active ⇒ Meter(StreamingLeg)`). It sits on the shared tail rather than on the
/// ALSA leg so every program-audio shape — device, silence, and passthrough alike —
/// is metered by exactly one tap, and what it reports is the audio actually being
/// encoded (a failover to the silence companion reads as the floor, truthfully).
pub(crate) fn build_program_audio_tail(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    head: &gst::Element,
    encoder: &gst::Element,
    parser: &gst::Element,
) -> Result<gst::Pad, EngineError> {
    let queue = make("queue")?;
    let level = make_program_level()?;
    let a_delay = make("identity")?;
    a_delay.set_property("name", AUDIO_DELAY_ELEMENT);
    for e in [&queue, &level, &a_delay, encoder, parser] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add audio tail element: {err}")))?;
    }
    link(head, &queue)?;
    link(&queue, &level)?;
    link(&level, &a_delay)?;
    link(&a_delay, encoder)?;
    link(encoder, parser)?;

    let mux_sink = mux
        .request_pad_simple("sink_%d")
        .ok_or_else(|| EngineError::Internal("mpegtsmux denied an audio sink pad".into()))?;
    let parser_src = parser
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio parser has no src pad".into()))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| EngineError::Internal(format!("link program audio into mux: {e}")))?;
    Ok(mux_sink)
}

/// The program-audio `level` tap: same 100 ms post interval as the idle sidecar and
/// the host's `LevelThrottle`, so the ≤10 Hz meter contract holds on both owners.
fn make_program_level() -> Result<gst::Element, EngineError> {
    let level = make("level")?;
    level.set_property("name", PROGRAM_LEVEL_ELEMENT);
    level.set_property("post-messages", true);
    level.set_property("interval", PROGRAM_LEVEL_INTERVAL_NS);
    Ok(level)
}

/// Make the encode `(encoder, parser)` pair for a program audio branch up front —
/// a missing factory fails here, before any pipeline mutation, so a best-effort
/// caller can degrade to video-only without leaving orphaned elements.
pub(crate) fn make_audio_encode_pair(
    branch: &NetworkAudioBranch,
) -> Result<(gst::Element, gst::Element), EngineError> {
    Ok((make(branch.encoder)?, make(branch.parser)?))
}

/// Attach a single silent-audio leg (`audiotestsrc wave=silence`) into the program
/// mux. A valid, always-present audio track that is NEVER a test tone — the
/// `default`/no-device capture case and the device-branch's own companion source.
pub(crate) fn make_silence_source() -> Result<gst::Element, EngineError> {
    let src = make("audiotestsrc")?;
    src.set_property("is-live", true);
    src.set_property_from_str("wave", "silence");
    Ok(src)
}

/// Attach the silence-only program audio branch (no switch, no actuator) into
/// `mux` and apply the initial signed A/V delay.
pub(crate) fn attach_silence_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    branch: &NetworkAudioBranch,
    delay_ms: i32,
) -> Result<(), EngineError> {
    let src = make_silence_source()?;
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter.set_property("caps", &caps);
    let (encoder, parser) = make_audio_encode_pair(branch)?;
    for e in [&src, &convert, &resample, &capsfilter] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add silence element: {err}")))?;
    }
    link(&src, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    build_program_audio_tail(pipeline, mux, &capsfilter, &encoder, &parser)?;
    set_audio_delay_signed(pipeline, delay_ms);
    Ok(())
}

/// Attach the device⇄silence program audio branch into `mux`: a backend-specific
/// device leg (priority 0) and an `audiotestsrc wave=silence` companion (priority
/// one) into a manual `fallbackswitch`, then the shared tail. The device leg starts
/// active; the actuator drives the switch thereafter.
pub(crate) fn attach_device_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    device_id: &str,
    device: &ResolvedAudioDevice,
    branch: &NetworkAudioBranch,
    delay_ms: i32,
) -> Result<ProgramAudioBranch, EngineError> {
    attach_device_audio_with_factory(
        pipeline,
        mux,
        DeviceAudioAttach {
            device_id,
            device,
            branch,
            delay_ms,
        },
        Arc::new(realize_audio_source),
    )
}

fn attach_device_audio_with_factory(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    attach: DeviceAudioAttach<'_>,
    source_factory: Arc<AudioSourceFactory>,
) -> Result<ProgramAudioBranch, EngineError> {
    let (encoder, parser) = make_audio_encode_pair(attach.branch)?;
    let switch = make("fallbackswitch")?;
    switch.set_property("auto-switch", false);
    switch.set_property("timeout", DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000);
    pipeline
        .add(&switch)
        .map_err(|e| EngineError::Internal(format!("add audio fallbackswitch: {e}")))?;

    let source_spec = program_audio_source_spec(attach.device.backend(), attach.device.target());
    let source = source_factory(&source_spec).map_err(|_| {
        audio_device_unavailable(attach.device.backend(), attach.device.selection())
    })?;
    pipeline
        .add(&source)
        .map_err(|e| EngineError::Internal(format!("add audio source: {e}")))?;
    let (device_head, device_pad) = build_audio_leg_chain(pipeline, &switch, 0)?;
    link(&source, &device_head)?;

    let silence = make_silence_source()?;
    pipeline
        .add(&silence)
        .map_err(|e| EngineError::Internal(format!("add silence source: {e}")))?;
    let (silence_head, silence_pad) = build_audio_leg_chain(pipeline, &switch, 1)?;
    link(&silence, &silence_head)?;

    switch.set_property("active-pad", &device_pad);
    build_program_audio_tail(pipeline, mux, &switch, &encoder, &parser)?;
    set_audio_delay_signed(pipeline, attach.delay_ms);

    Ok(ProgramAudioBranch {
        pipeline: pipeline.clone(),
        switch,
        device_id: attach.device_id.to_string(),
        device: attach.device.selection().to_string(),
        device_pad,
        silence_pad,
        device_head,
        source_spec,
        source,
        source_factory,
        active: AudioLeg::Device,
        rebuild_failure_log: matches!(
            AlsaPcmSpec::classify(attach.device.selection()),
            AlsaPcmSpec::Opaque(_)
        )
        .then(FailureLogLimiter::default),
    })
}

/// The session-owned actuator loop: poll the device leg's health every 250 ms and
/// drive the device⇄silence switch (failover to silence on starve, re-select the
/// device on recovery, rebuild the selected backend source while failed). Torn down with the
/// session via `stop`.
pub(crate) fn audio_actuator_loop(branch: Arc<Mutex<ProgramAudioBranch>>, stop: Arc<AtomicBool>) {
    let started = Instant::now();
    let mut actuator = AudioActuator::new();
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(250));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now_ms = started.elapsed().as_millis() as u64;
        let healthy = branch.lock().device_healthy();
        match actuator.poll(healthy, now_ms) {
            AudioAction::None => {}
            AudioAction::SelectSilence => branch.lock().select(AudioLeg::Silence),
            AudioAction::SelectDevice => branch.lock().select(AudioLeg::Device),
            AudioAction::RebuildDevice => {
                let mut branch = branch.lock();
                if let Err(error) = branch.rebuild() {
                    branch.report_rebuild_failure(&error, Instant::now());
                }
            }
        }
    }
}

#[cfg(test)]
mod failure_log_tests {
    use super::*;

    use cerastream_core::config::AudioBackend;
    use cerastream_core::sources::{DiscoveredDevice, NullSink, PipeWireNodeIdentity};

    const BACKENDS: [AudioBackend; 2] = [AudioBackend::Alsa, AudioBackend::Pipewire];

    #[test]
    fn opaque_rebuild_failures_are_rate_limited_beyond_the_retry_cadence() {
        let start = Instant::now();
        let mut limiter = FailureLogLimiter::default();

        assert!(limiter.should_emit(start));
        assert!(!limiter.should_emit(start + Duration::from_secs(3)));
        assert!(!limiter.should_emit(start + Duration::from_secs(27)));
        assert!(limiter.should_emit(start + OPAQUE_REBUILD_LOG_INTERVAL));
    }

    #[test]
    fn both_backends_share_preflight_attach_failover_and_rebuild_behavior() {
        if gst::init().is_err()
            || [
                "mpegtsmux",
                "fallbackswitch",
                "audiotestsrc",
                "audioconvert",
                "audioresample",
                "capsfilter",
                "opusenc",
                "opusparse",
                "identity",
                "queue",
                "level",
                "fakesink",
            ]
            .into_iter()
            .any(|factory| gst::ElementFactory::find(factory).is_none())
        {
            eprintln!("SKIP program-audio backend table: GStreamer test factories unavailable");
            return;
        }

        for backend in BACKENDS {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_by_factory = Arc::clone(&seen);
            let factory: Arc<AudioSourceFactory> = Arc::new(move |spec| {
                seen_by_factory.lock().push(spec.clone());
                let source = make("audiotestsrc")?;
                source.set_property("is-live", true);
                Ok(source)
            });

            preflight::probe_audio_open_with_factory(
                backend,
                "hw:CARD=program",
                Duration::from_millis(100),
                Arc::clone(&factory),
            )
            .unwrap_or_else(|error| panic!("{backend} preflight must pass: {error}"));

            let pipeline = gst::Pipeline::new();
            let mux = make("mpegtsmux").expect("mpegtsmux");
            pipeline.add(&mux).expect("add mux");
            let encoder = NetworkAudioBranch {
                encoder: "opusenc",
                parser: "opusparse",
            };
            let resolved = ResolvedAudioDevice::new(backend, "hw:CARD=program", "hw:CARD=program");
            let mut branch = attach_device_audio_with_factory(
                &pipeline,
                &mux,
                DeviceAudioAttach {
                    device_id: "program",
                    device: &resolved,
                    branch: &encoder,
                    delay_ms: 0,
                },
                factory,
            )
            .unwrap_or_else(|error| panic!("{backend} attach must pass: {error}"));

            assert_eq!(branch.active_id(), "program");
            branch.select(AudioLeg::Silence);
            assert_eq!(branch.active_id(), AUDIO_SILENCE_LEG_ID);
            branch
                .rebuild()
                .unwrap_or_else(|error| panic!("{backend} rebuild must pass: {error}"));
            assert_eq!(
                branch.active_id(),
                AUDIO_SILENCE_LEG_ID,
                "rebuild must preserve sticky silence until health recovery"
            );
            branch.select(AudioLeg::Device);
            assert_eq!(branch.active_id(), "program");

            let seen = seen.lock();
            assert_eq!(
                seen.len(),
                3,
                "preflight, attach, and rebuild use one factory"
            );
            let expected_factory = match backend {
                AudioBackend::Alsa => "alsasrc",
                AudioBackend::Pipewire => "pipewiresrc",
            };
            assert!(seen.iter().all(|spec| spec.factory == expected_factory));
            let _ = pipeline.set_state(gst::State::Null);
        }
    }

    #[test]
    fn unmappable_explicit_pipewire_selection_is_typed_and_never_substituted() {
        let now = Instant::now();
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        registry.observe_added(
            DiscoveredDevice::audio("Other microphone", "hw:CARD=other")
                .with_alsa_card_id("other")
                .with_pipewire_node(PipeWireNodeIdentity {
                    node_name: Some("alsa_input.other".to_string()),
                    alsa_card_id: Some("other".to_string()),
                    ..PipeWireNodeIdentity::default()
                }),
            now,
        );
        registry.flush(now);

        let error = resolve_audio_device(AudioBackend::Pipewire, "hw:CARD=missing", &registry)
            .expect_err("an explicit unknown card must fail before preflight");

        assert!(matches!(
            error,
            EngineError::ParamsInvalid(ref message)
                if message == "audio-device-unavailable: PipeWire capture device 'hw:CARD=missing' is busy or unavailable"
        ));
        assert_eq!(
            registry.pipewire_target("hw:CARD=other").as_deref(),
            Some("alsa_input.other"),
            "the alternate live node proves substitution was possible but forbidden"
        );
    }

    #[test]
    fn pipewire_program_preserves_an_explicit_opaque_target_verbatim() {
        let registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        let target = "custom-source:studio-mic";

        let resolved = resolve_audio_device(AudioBackend::Pipewire, target, &registry)
            .expect("opaque targets do not require a card-registry row");

        assert_eq!(resolved.selection(), target);
        assert_eq!(resolved.target(), target);
    }
}
