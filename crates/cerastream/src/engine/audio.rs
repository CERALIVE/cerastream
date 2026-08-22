//! Program audio branch (device<->silence switch), audio-leg assembly, and the
//! health actuator loop, extracted from the engine facade (E5, no behavior change).

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::AudioCodec;
use cerastream_core::sources::AlsaPcmSpec;
use cerastream_core::switching::{DEFAULT_AUDIO_CAPS, DEFAULT_FAILOVER_TIMEOUT_MS};
use cerastream_ipc::error::EngineError;

use crate::audio::{AudioAction, AudioActuator, AudioLeg};

mod alsa_retry;

use super::encode::{link, make, set_audio_delay_signed};
use super::network::NetworkAudioBranch;
use super::{AUDIO_DELAY_ELEMENT, PROGRAM_LEVEL_ELEMENT, PROGRAM_LEVEL_INTERVAL_NS};
use alsa_retry::{retry_while_unavailable, ALSA_BUSY_RETRY_INTERVAL, ALSA_BUSY_RETRY_WINDOW};

/// Switch-pad id of the silence companion leg (`switch-audio` targets it, and the
/// actuator names it on failover).
pub(crate) const AUDIO_SILENCE_LEG_ID: &str = "silence";

const OPAQUE_REBUILD_LOG_INTERVAL: Duration = Duration::from_secs(30);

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
/// leg's `is-healthy`, drives `active-pad`, and rebuilds the ALSA source in place
/// on a starve (a USB replug does not self-heal an `alsasrc`).
pub(crate) struct ProgramAudioBranch {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    device_id: String,
    device: String,
    device_pad: gst::Pad,
    silence_pad: gst::Pad,
    device_head: gst::Element,
    alsasrc: gst::Element,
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

    /// The ALSA device string this branch opened (`hw:CARD=…`).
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

    /// Recreate the `alsasrc`, re-link it into the leg head, and sync its state —
    /// the explicit device recovery a starved/errored source cannot do itself.
    fn rebuild(&mut self) -> Result<(), EngineError> {
        let _ = self.alsasrc.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&self.alsasrc);
        let src = make("alsasrc")?;
        src.set_property("device", &self.device);
        self.pipeline
            .add(&src)
            .map_err(|e| EngineError::Internal(format!("re-add alsasrc: {e}")))?;
        link(&src, &self.device_head)?;
        src.sync_state_with_parent()
            .map_err(|e| EngineError::Internal(format!("sync rebuilt alsasrc: {e}")))?;
        self.alsasrc = src;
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

/// Attach the device⇄silence program audio branch into `mux`: an `alsasrc` device
/// leg (priority 0) and an `audiotestsrc wave=silence` companion (priority 1) into
/// a manual `fallbackswitch`, then the shared `a_delay → encoder → parser → mux`
/// tail. The device leg starts active; the actuator drives the switch thereafter.
pub(crate) fn attach_device_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    device_id: &str,
    device: &str,
    branch: &NetworkAudioBranch,
    delay_ms: i32,
) -> Result<ProgramAudioBranch, EngineError> {
    let (encoder, parser) = make_audio_encode_pair(branch)?;
    let switch = make("fallbackswitch")?;
    switch.set_property("auto-switch", false);
    switch.set_property("timeout", DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000);
    pipeline
        .add(&switch)
        .map_err(|e| EngineError::Internal(format!("add audio fallbackswitch: {e}")))?;

    let alsasrc = make("alsasrc")?;
    alsasrc.set_property("device", device);
    pipeline
        .add(&alsasrc)
        .map_err(|e| EngineError::Internal(format!("add alsasrc: {e}")))?;
    let (device_head, device_pad) = build_audio_leg_chain(pipeline, &switch, 0)?;
    link(&alsasrc, &device_head)?;

    let silence = make_silence_source()?;
    pipeline
        .add(&silence)
        .map_err(|e| EngineError::Internal(format!("add silence source: {e}")))?;
    let (silence_head, silence_pad) = build_audio_leg_chain(pipeline, &switch, 1)?;
    link(&silence, &silence_head)?;

    switch.set_property("active-pad", &device_pad);
    build_program_audio_tail(pipeline, mux, &switch, &encoder, &parser)?;
    set_audio_delay_signed(pipeline, delay_ms);

    Ok(ProgramAudioBranch {
        pipeline: pipeline.clone(),
        switch,
        device_id: device_id.to_string(),
        device: device.to_string(),
        device_pad,
        silence_pad,
        device_head,
        alsasrc,
        active: AudioLeg::Device,
        rebuild_failure_log: matches!(AlsaPcmSpec::classify(device), AlsaPcmSpec::Opaque(_))
            .then(FailureLogLimiter::default),
    })
}

/// Pre-flight whether `device` can be opened for capture, bounded, retrying a
/// busy device across [`ALSA_BUSY_RETRY_WINDOW`] so the engine's own idle-meter
/// handoff is never mistaken for an invalid configuration.
pub(crate) fn probe_alsa_open(device: &str, timeout: Duration) -> Result<(), EngineError> {
    retry_while_unavailable(ALSA_BUSY_RETRY_WINDOW, ALSA_BUSY_RETRY_INTERVAL, || {
        probe_alsa_open_once(device, timeout)
    })
}

/// One bounded open attempt. A busy/absent device (or a missing `alsasrc`) is an
/// ALSA `ResourceError`, which becomes the typed `audio-device-unavailable:`
/// start failure — never a silently audio-less stream. `Ok(())` means the device
/// opened and reached PLAYING.
fn probe_alsa_open_once(device: &str, timeout: Duration) -> Result<(), EngineError> {
    let pipeline = gst::Pipeline::new();
    let src = make("alsasrc")?;
    src.set_property("device", device);
    let sink = make("fakesink")?;
    sink.set_property("sync", false);
    sink.set_property("async", false);
    pipeline
        .add_many([&src, &sink])
        .map_err(|e| EngineError::Internal(format!("add alsa probe: {e}")))?;
    link(&src, &sink)?;

    let outcome = (|| {
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| audio_device_unavailable(device))?;
        let (res, cur, _) = pipeline.state(gst::ClockTime::from_mseconds(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        ));
        if res.is_ok() && cur == gst::State::Playing {
            return Ok(());
        }
        Err(audio_device_unavailable(device))
    })();
    let _ = pipeline.set_state(gst::State::Null);
    outcome
}

/// The typed, machine-stable audio-open failure — `cerastream.params.invalid`
/// with the stable `audio-device-unavailable:` prefix (the frozen `EngineError`
/// enum cannot gain a variant within the protocol major; the prefix is the wire
/// contract CeraUI matches on).
pub(crate) fn audio_device_unavailable(device: &str) -> EngineError {
    EngineError::ParamsInvalid(format!(
        "audio-device-unavailable: ALSA capture device '{device}' is busy or unavailable"
    ))
}

/// The session-owned actuator loop: poll the device leg's health every 250 ms and
/// drive the device⇄silence switch (failover to silence on starve, re-select the
/// device on recovery, rebuild the ALSA source while failed). Torn down with the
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
    fn missing_opaque_pcm_keeps_the_typed_start_failure_prefix() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let error = audio_device_unavailable(pcm);

        assert!(error.to_string().contains("audio-device-unavailable:"));
        assert!(error.to_string().contains(pcm));
    }
}
