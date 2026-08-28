//! ALSA capture pre-flight: whether the program can open this audio device at all,
//! and the typed failure the answer becomes on the wire.
//!
//! Split out of [`super`] so the program-audio module keeps only what its own doc
//! names — the device⇄silence branch, leg assembly, and the health actuator. This
//! is a different question from all three: it runs BEFORE any program pipeline
//! exists, it mutates nothing, and its whole output is one verdict.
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

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_ipc::error::EngineError;

use super::super::encode::{link, make};

mod alsa_retry;

use alsa_retry::{retry_while_unavailable, ALSA_BUSY_RETRY_INTERVAL, ALSA_BUSY_RETRY_WINDOW};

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
pub(super) fn audio_device_unavailable(device: &str) -> EngineError {
    EngineError::ParamsInvalid(format!(
        "audio-device-unavailable: ALSA capture device '{device}' is busy or unavailable"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_opaque_pcm_keeps_the_typed_start_failure_prefix() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let error = audio_device_unavailable(pcm);

        assert!(error.to_string().contains("audio-device-unavailable:"));
        assert!(error.to_string().contains(pcm));
    }

    #[test]
    fn unavailable_audio_is_a_typed_params_error_not_an_internal_error() {
        let error = audio_device_unavailable("hw:CARD=missing");

        assert!(matches!(error, EngineError::ParamsInvalid(_)));
    }
}
