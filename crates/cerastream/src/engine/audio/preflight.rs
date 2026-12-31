//! Audio capture pre-flight: whether the selected backend can open this device,
//! and the typed failure the answer becomes on the wire.
//!
//! Split out of [`super`] so the program-audio module keeps only what its own doc
//! names — the device⇄silence branch, leg assembly, and the health actuator. This
//! is a different question from all three: it runs BEFORE any program pipeline
//! exists and returns a verdict. A missing kernel-backed PipeWire node can
//! request one bounded card re-enumeration before that verdict.
//!
//! The verdict is a published contract, which is why it lives with the probe rather
//! than beside the graph builders: `audio-device-unavailable:` is the stable prefix
//! CeraUI matches on to tell "your audio device is busy" apart from every other
//! `cerastream.params.invalid`. The frozen `EngineError` enum cannot gain a variant
//! within the protocol major, so the prefix IS the taxonomy.
//!
//! The bounded busy-retry policy the probe runs under lives beside it in
//! [`alsa_retry`] — it has no other caller, and the reason it exists (the engine's
//! own idle-meter handoff releasing the card a beat before the probe opens it) is
//! only meaningful here.

use std::str::FromStr;
use std::time::{Duration, Instant};

use super::super::encode::property_error;
use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_ipc::error::EngineError;

use super::super::encode::{link, make};
use super::super::mic_routes::{CaptureRelease, RELEASE_WAIT};
use super::{program_audio_source_spec, AudioSourceFactory};
use cerastream_core::config::AudioBackend;
use cerastream_core::switching::DEFAULT_AUDIO_CAPS;

mod alsa_retry;
#[cfg(test)]
mod close_tests;
mod reprobe;
#[cfg(test)]
#[path = "preflight/reprobe_tests.rs"]
mod reprobe_tests;

use alsa_retry::{retry_while_unavailable, ALSA_BUSY_RETRY_INTERVAL, ALSA_BUSY_RETRY_WINDOW};
pub(crate) use reprobe::can_reprobe;
#[cfg(test)]
pub(crate) use reprobe::{resolve_with_reprobe, Reprobe};

const PROGRAM_AUDIO_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(3);

const fn program_audio_preflight_timeout(_backend: AudioBackend) -> Duration {
    PROGRAM_AUDIO_PREFLIGHT_TIMEOUT
}

/// Resolve a selection, optionally re-enumerating its kernel card, and return
/// the remaining open budget for the source probe.
pub(crate) fn resolve_selected_audio(
    backend: AudioBackend,
    selection: &str,
    registry: &std::sync::Mutex<cerastream_core::sources::DeviceRegistry>,
) -> Result<(super::ResolvedAudioDevice, Duration), EngineError> {
    let (target, timeout) = match backend {
        AudioBackend::Alsa => (
            selection.to_string(),
            program_audio_preflight_timeout(backend),
        ),
        AudioBackend::Pipewire => reprobe::resolve(selection, registry)?,
    };
    Ok((
        super::ResolvedAudioDevice::new(backend, selection, &target),
        timeout,
    ))
}

/// Pre-flight whether `device` can be opened through `backend`. Both backends
/// carry ADR-0007's same three-second open budget. ALSA retains its bounded
/// handoff retry; PipeWire probes `pipewiresrc`, which resolves `target-object`
/// through the daemon registry and never raw-opens the kernel PCM.
#[cfg(test)]
pub(crate) fn probe_audio_open_with_factory(
    backend: AudioBackend,
    device: &str,
    timeout: Duration,
    source_factory: std::sync::Arc<AudioSourceFactory>,
) -> Result<(), EngineError> {
    probe_with_safety(
        backend,
        device,
        timeout,
        source_factory,
        &super::AudioSafety {
            kept: Some(std::sync::Arc::default()),
            cancel: None,
        },
    )
}

pub(in crate::engine) fn probe_program_audio(
    backend: AudioBackend,
    device: &str,
    timeout: Option<Duration>,
    safety: &super::AudioSafety,
) -> Result<(), EngineError> {
    probe_with_safety(
        backend,
        device,
        timeout.unwrap_or_else(|| program_audio_preflight_timeout(backend)),
        std::sync::Arc::new(super::realize_audio_source),
        safety,
    )
}

fn probe_with_safety(
    backend: AudioBackend,
    device: &str,
    timeout: Duration,
    source_factory: std::sync::Arc<AudioSourceFactory>,
    safety: &super::AudioSafety,
) -> Result<(), EngineError> {
    safety.admit()?;
    let unavailable = || audio_device_unavailable(backend, device);
    let owner = safety
        .kept
        .as_deref()
        .filter(|_| safety.available(backend, device, device))
        .ok_or_else(unavailable)?;
    let deadline = owner.deadline(timeout);
    match backend {
        AudioBackend::Alsa => {
            // Only a refused open followed by confirmed NULL is retryable.
            // Ending the busy loop is not itself proof of a successful probe.
            let mut confirmed = false;
            let attempt = || {
                safety.admit()?;
                if !safety.available(backend, device, device) || Instant::now() >= deadline {
                    return Ok(());
                }
                let built = build_audio_probe_pipeline(backend, device, source_factory.as_ref());
                safety.admit()?;
                let pipeline = built?;
                owner.remember_mic(pipeline.upcast_ref(), backend, device, device);
                let playing = probe_playing(&pipeline, deadline, deadline, owner, safety);
                let cutoff = deadline.min(owner.deadline(RELEASE_WAIT));
                let closed = owner.close_until(&pipeline, cutoff);
                safety.admit()?;
                if closed && Instant::now() < cutoff {
                    if playing == Some(false) {
                        return Err(unavailable());
                    }
                    confirmed = playing == Some(true);
                }
                Ok(())
            };
            retry_while_unavailable(
                timeout.min(ALSA_BUSY_RETRY_WINDOW),
                ALSA_BUSY_RETRY_INTERVAL,
                attempt,
            )?;
            confirmed.then_some(()).ok_or_else(unavailable)
        }
        AudioBackend::Pipewire => {
            let pipeline = build_audio_probe_pipeline(backend, device, source_factory.as_ref())?;
            owner.remember_mic(pipeline.upcast_ref(), backend, device, device);
            probe_pipewire(&pipeline, deadline, owner, safety)?
                .then_some(())
                .ok_or_else(unavailable)
        }
    }
}

fn probe_playing(
    pipeline: &gst::Pipeline,
    deadline: Instant,
    cutoff: Instant,
    owner: &CaptureRelease,
    safety: &super::AudioSafety,
) -> Option<bool> {
    owner.retain(pipeline);
    let admission = safety.clone();
    owner.transition_until(pipeline, cutoff, move |element| {
        if admission.admit().is_err() || element.set_state(gst::State::Playing).is_err() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (status, current, _) = element.state(gst::ClockTime::from_nseconds(
            u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX),
        ));
        status.is_ok() && current == gst::State::Playing
    })
}

/// PLAYING can precede GstBaseSrc's first unlock_stop. Closing then can let
/// that callback clear both shutdown requests just before a blocking read.
fn probe_pipewire(
    pipeline: &gst::Pipeline,
    deadline: Instant,
    owner: &CaptureRelease,
    safety: &super::AudioSafety,
) -> Result<bool, EngineError> {
    let sink = pipeline
        .iterate_sinks()
        .into_iter()
        .next()
        .and_then(Result::ok)
        .and_then(|sink| sink.static_pad("sink"))
        .ok_or_else(|| EngineError::Internal("audio probe has no sink pad".into()))?;
    let (first, delivery) = std::sync::mpsc::channel();
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let _ = first.send(());
        gst::PadProbeReturn::Remove
    });

    // A preceding mix input may have consumed the entire wait. Still try
    // PLAYING and check its state immediately, as before. The worker and
    // close share the same outer cutoff; neither extends the buffer wait.
    let cutoff = deadline + RELEASE_WAIT;
    let playing = probe_playing(pipeline, deadline, cutoff, owner, safety) == Some(true);
    if playing {
        // Only the program bridge decides whether delivery is timely.
        let _ = delivery.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    // Even on timeout the clear may still be outstanding. Keep the worker
    // and pipeline with the launch owner until NULL is confirmed.
    let closed = owner.close_until(pipeline, cutoff.min(owner.deadline(RELEASE_WAIT)));
    safety.admit()?;
    Ok(playing && closed)
}

pub(in crate::engine) fn probe_verified_audio(
    backend: AudioBackend,
    device: &str,
    deadline: std::time::Instant,
    source_factory: std::sync::Arc<AudioSourceFactory>,
    release: &CaptureRelease,
) -> Result<(), EngineError> {
    let probe = || {
        release.admit()?;
        if std::time::Instant::now() >= deadline {
            return Err(super::super::mic_routes::unavailable());
        }
        let pipeline = build_audio_probe_pipeline_owned(
            backend,
            device,
            source_factory.as_ref(),
            Some(release),
        )?;
        release.retain(&pipeline);
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let cancel = release.cancel();
        let playing = release.transition(&pipeline, remaining, move |pipeline| {
            if cancel
                .as_ref()
                .is_some_and(|cancel| cancel.check().is_err())
            {
                return None;
            }
            if pipeline.set_state(gst::State::Playing).is_err() {
                return Some(false);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let (status, current, _) = pipeline.state(gst::ClockTime::from_nseconds(
                u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX),
            ));
            Some(status.is_ok() && current == gst::State::Playing)
        });
        #[cfg(test)]
        release.timing.note(match playing.flatten() {
            Some(true) => "probe PLAYING; closing",
            Some(false) => "probe PLAYING refused; closing",
            None => "probe PLAYING missing receipt or cancelled; closing",
        });
        if !release.close(&pipeline) || std::time::Instant::now() >= deadline {
            #[cfg(test)]
            release.timing.note("probe close or deadline refused");
            return Err(super::super::mic_routes::unavailable());
        }
        release.admit()?;
        match playing.flatten() {
            Some(true) => Ok(()),
            Some(false) => Err(audio_device_unavailable(backend, device)),
            None => Err(super::super::mic_routes::unavailable()),
        }
    };
    match backend {
        AudioBackend::Alsa => {
            let window = deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(ALSA_BUSY_RETRY_WINDOW);
            retry_while_unavailable(window, ALSA_BUSY_RETRY_INTERVAL, probe)
        }
        AudioBackend::Pipewire => probe(),
    }
}

fn build_audio_probe_pipeline(
    backend: AudioBackend,
    device: &str,
    source_factory: &AudioSourceFactory,
) -> Result<gst::Pipeline, EngineError> {
    build_audio_probe_pipeline_owned(backend, device, source_factory, None)
}

fn build_audio_probe_pipeline_owned(
    backend: AudioBackend,
    device: &str,
    source_factory: &AudioSourceFactory,
    release: Option<&CaptureRelease>,
) -> Result<gst::Pipeline, EngineError> {
    let pipeline = gst::Pipeline::new();
    let source_spec = program_audio_source_spec(backend, device);
    let src = source_factory(&source_spec).map_err(|error| {
        if release.is_some() {
            error
        } else {
            audio_device_unavailable(backend, device)
        }
    })?;
    let leaf = release.map(|release| release.guard(&src));
    let sink = make("fakesink")?;
    sink.set_property_checked("sync", false)
        .map_err(property_error)?;
    sink.set_property_checked("async", false)
        .map_err(property_error)?;

    match backend {
        AudioBackend::Alsa => {
            pipeline
                .add_many([&src, &sink])
                .map_err(|e| EngineError::Internal(format!("add audio probe: {e}")))?;
            link(&src, &sink)?;
        }
        AudioBackend::Pipewire => {
            let convert = make("audioconvert")?;
            let resample = make("audioresample")?;
            let capsfilter = make("capsfilter")?;
            let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS).map_err(|e| {
                EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}"))
            })?;
            capsfilter
                .set_property_checked("caps", &caps)
                .map_err(property_error)?;
            pipeline
                .add_many([&src, &convert, &resample, &capsfilter, &sink])
                .map_err(|e| EngineError::Internal(format!("add audio probe: {e}")))?;
            link(&src, &convert)?;
            link(&convert, &resample)?;
            link(&resample, &capsfilter)?;
            link(&capsfilter, &sink)?;
        }
    }

    if let Some(leaf) = leaf {
        leaf.transfer();
    }
    Ok(pipeline)
}

/// The typed, machine-stable audio-open failure — `cerastream.params.invalid`
/// with the stable `audio-device-unavailable:` prefix (the frozen `EngineError`
/// enum cannot gain a variant within the protocol major; the prefix is the wire
/// contract CeraUI matches on).
pub(crate) fn audio_device_unavailable(backend: AudioBackend, device: &str) -> EngineError {
    let backend = match backend {
        AudioBackend::Alsa => "ALSA",
        AudioBackend::Pipewire => "PipeWire",
    };
    EngineError::ParamsInvalid(format!(
        "audio-device-unavailable: {backend} capture device '{device}' is busy or unavailable"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_testkit::skip;

    use std::str::FromStr;
    use std::sync::Arc;

    use cerastream_core::config::AudioBackend;
    use cerastream_core::switching::DEFAULT_AUDIO_CAPS;

    const BACKENDS: [AudioBackend; 2] = [AudioBackend::Alsa, AudioBackend::Pipewire];

    fn fake_daemon_source(
        spec: &cerastream_core::graph::ElementSpec,
    ) -> Result<gst::Element, EngineError> {
        let target = spec
            .props
            .first()
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        if target == "absent" {
            return Err(EngineError::Internal("fake source unavailable".to_string()));
        }
        let source = gst::ElementFactory::make("audiotestsrc")
            .build()
            .map_err(|error| EngineError::Internal(format!("build fake audio source: {error}")))?;
        source.set_property("is-live", true);
        Ok(source)
    }

    #[test]
    fn both_backends_share_the_three_second_preflight_budget() {
        for backend in BACKENDS {
            assert_eq!(
                program_audio_preflight_timeout(backend),
                Duration::from_secs(3)
            );
        }
    }

    #[test]
    fn pipewire_preflight_builds_the_negotiated_program_audio_shape() {
        // Given the real plugins used by the program-audio normalization chain.
        if gst::init().is_err()
            || [
                "audiotestsrc",
                "audioconvert",
                "audioresample",
                "capsfilter",
                "fakesink",
            ]
            .into_iter()
            .any(|factory| gst::ElementFactory::find(factory).is_none())
        {
            skip!("negotiated PipeWire preflight: GStreamer factories unavailable");
            return;
        }
        let factory: Arc<AudioSourceFactory> = Arc::new(fake_daemon_source);

        // When the production preflight graph is assembled for a PipeWire target.
        let pipeline =
            build_audio_probe_pipeline(AudioBackend::Pipewire, "present", factory.as_ref())
                .expect("PipeWire preflight graph builds");

        // Then every source buffer must traverse conversion, resampling, and the
        // same fixed raw-audio caps used by the real program leg before the sink.
        let mut elements = pipeline.iterate_elements();
        let mut current = loop {
            let element = elements
                .next()
                .expect("pipeline element iteration succeeds")
                .expect("preflight pipeline carries its source");
            if element
                .factory()
                .is_some_and(|candidate| candidate.name() == "audiotestsrc")
            {
                break element;
            }
        };
        let expected_caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS).expect("audio caps parse");
        let mut factories = Vec::new();
        loop {
            let factory = current.factory().expect("preflight element has a factory");
            factories.push(factory.name().to_string());
            if factory.name() == "capsfilter" {
                let caps = current.property::<gst::Caps>("caps");
                assert!(
                    caps.is_equal_fixed(&expected_caps),
                    "preflight caps must match the program-audio caps, got {caps}"
                );
            }
            let Some(src_pad) = current.static_pad("src") else {
                break;
            };
            let peer = src_pad
                .peer()
                .expect("preflight element is linked downstream");
            current = peer
                .parent_element()
                .expect("preflight peer belongs to an element");
        }
        assert_eq!(
            factories,
            [
                "audiotestsrc",
                "audioconvert",
                "audioresample",
                "capsfilter",
                "fakesink"
            ]
        );
    }

    #[test]
    fn both_backends_pass_the_same_bounded_source_probe_table() {
        if gst::init().is_err()
            || ["audiotestsrc", "fakesink"]
                .into_iter()
                .any(|factory| gst::ElementFactory::find(factory).is_none())
        {
            skip!("backend preflight table: GStreamer test factories unavailable");
            return;
        }
        let factory: Arc<AudioSourceFactory> = Arc::new(fake_daemon_source);

        for backend in BACKENDS {
            probe_audio_open_with_factory(
                backend,
                "present",
                Duration::from_millis(100),
                Arc::clone(&factory),
            )
            .unwrap_or_else(|error| panic!("{backend} fake source must pass preflight: {error}"));
        }
    }

    #[test]
    fn stopped_alsa_probe_does_not_admit_a_fresh_busy_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        gst::init().unwrap();
        let cancel = Arc::new(cerastream_transport::ReconnectCancel::default());
        let safety = super::super::AudioSafety {
            cancel: Some(Arc::clone(&cancel)),
            kept: Some(Arc::default()),
        };
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let source: Arc<AudioSourceFactory> = Arc::new(move |_| {
            assert_eq!(count.fetch_add(1, Ordering::Relaxed), 0);
            // The already-admitted attempt returns busy after Stop took effect.
            cancel.cancel();
            Err(audio_device_unavailable(AudioBackend::Alsa, "held"))
        });
        let result = probe_with_safety(
            AudioBackend::Alsa,
            "held",
            PROGRAM_AUDIO_PREFLIGHT_TIMEOUT,
            source,
            &safety,
        );
        assert!(matches!(result, Err(EngineError::StartCancelled)));
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_explicit_absent_pipewire_target_is_rejected_without_substitution() {
        if gst::init().is_err() {
            skip!("absent PipeWire target: GStreamer init failed");
            return;
        }
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen_by_factory = Arc::clone(&seen);
        let factory: Arc<AudioSourceFactory> = Arc::new(move |spec| {
            seen_by_factory.lock().push(spec.clone());
            fake_daemon_source(spec)
        });

        let error = probe_audio_open_with_factory(
            AudioBackend::Pipewire,
            "absent",
            Duration::from_millis(10),
            factory,
        )
        .expect_err("an explicit target with no live daemon node must fail closed");

        assert!(matches!(error, EngineError::ParamsInvalid(_)));
        assert!(error.to_string().contains("audio-device-unavailable:"));
        let seen = seen.lock();
        assert_eq!(seen.len(), 1, "PipeWire must not try a substitute source");
        assert_eq!(seen[0].factory, "pipewiresrc");
        assert_eq!(seen[0].prop_value("target-object"), Some("absent"));
    }

    #[test]
    fn missing_opaque_pcm_keeps_the_typed_start_failure_prefix() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let error = audio_device_unavailable(AudioBackend::Alsa, pcm);

        assert!(error.to_string().contains("audio-device-unavailable:"));
        assert!(error.to_string().contains(pcm));
    }

    #[test]
    fn alsa_boundary_probe_and_meters_refuse_before_open() {
        use cerastream_core::{graph::GraphError, preview::MeterSidecarPipeline};
        gst::init().unwrap();
        let device = "file:example";
        let result = build_audio_probe_pipeline(
            AudioBackend::Alsa,
            device,
            &super::super::realize_audio_source,
        );
        assert!(matches!(result, Err(EngineError::ParamsInvalid(message))
            if message.starts_with("audio-device-unavailable:")));
        for result in [
            MeterSidecarPipeline::realize(device),
            MeterSidecarPipeline::realize_with_backend(AudioBackend::Alsa, device),
        ] {
            assert!(
                matches!(result, Err(GraphError::Property { property, .. }) if property == "device")
            );
        }
    }

    #[test]
    fn unavailable_audio_is_a_typed_params_error_not_an_internal_error() {
        let error = audio_device_unavailable(AudioBackend::Alsa, "hw:CARD=missing");

        assert!(matches!(
            error,
            EngineError::ParamsInvalid(ref message)
                if message == "audio-device-unavailable: ALSA capture device 'hw:CARD=missing' is busy or unavailable"
        ));
    }
}
