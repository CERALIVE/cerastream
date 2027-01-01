//! Which ADR-0007 §7 `audio.mode` row a stream sits on — the ONE gate every
//! meter-lifecycle call consults.
//!
//! §7 gives each mode a defined row, and the three rows are genuinely different
//! protocols, not shades of one:
//!
//! | row | idle | live | exclusivity |
//! |---|---|---|---|
//! | `alsa-device` | sidecar | streaming leg | full ALSA lease; no PipeWire handoff |
//! | `embedded-HDMI` | none of its own | streaming leg | ALSA lease states; PipeWire source overlay |
//! | `none` / silence | — | **never a real level** | **no lease attempt at all** |
//!
//! The engine used to drive the handoff on EVERY start, deciding only whether it
//! could name a card. That collapses the third row into the second: a silence or
//! disabled stream released a healthy idle sidecar it had no use for, entered the
//! streaming-owner state, and then either published the synthetic program floor as
//! a real streaming level or sat out the streaming-delivery timeout before
//! reporting `unavailable`. Both are the "never a real level" row saying something.
//!
//! Deriving the row from [`resolve_audio_plan`] — the same resolver the graph
//! builder uses — is what keeps the meter's belief and the graph that was actually
//! built from diverging.

use cerastream_ipc::messages::StartParams;

use crate::audio::{resolve_audio_plan, AudioPlan};

use crate::engine::capture::{capture_intent_from_pipeline, network_leg};

/// The ADR-0007 §7 row a stream's audio plan resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MeterMode {
    /// `alsa-device`: the program opens this target; ALSA leases it, PipeWire shares it.
    Device(String),
    /// `embedded-HDMI`: no ALSA card of its own; the streaming leg is the meter.
    ProgramAudio,
    /// `none`/silence: parked `ModeNone` — no lease attempt, no program levels.
    ModeNone,
}

impl MeterMode {
    /// The ALSA-address-space target the launch will open. A mix names its primary
    /// input here, and opens others this does not name.
    pub(crate) fn alsa_device(&self) -> Option<&str> {
        match self {
            Self::Device(device) => Some(device),
            Self::ProgramAudio | Self::ModeNone => None,
        }
    }

    /// Whether this row hands the meter to the streaming leg at all. `false` is
    /// the whole of the `none`/silence row: no handoff, no ownership, and no
    /// program-tail sample ever published as a level.
    pub(crate) const fn takes_the_lease(&self) -> bool {
        matches!(self, Self::Device(_) | Self::ProgramAudio)
    }
}

/// The meter row this `start` sits on, resolved from the SAME
/// [`resolve_audio_plan`] the graph builder uses.
///
/// `mode:"device"` with no device is a typed start failure the builder raises a
/// moment later; it opens no card either way, so it resolves to
/// [`MeterMode::ModeNone`] and performs no handoff.
pub(crate) fn meter_mode_for(params: &StartParams) -> MeterMode {
    let audio = params.audio.as_ref();
    if let Some(mode) = super::super::audio_mix::mix_meter_mode(audio) {
        return mode;
    }
    let plan = resolve_audio_plan(
        audio.and_then(|a| a.mode),
        audio.and_then(|a| a.device.as_deref()),
        requests_network_ingest(params),
    );
    match plan {
        Ok(AudioPlan::Device { device }) => MeterMode::Device(device),
        Ok(AudioPlan::NetworkEmbedded) => MeterMode::ProgramAudio,
        Ok(AudioPlan::Silence | AudioPlan::Disabled) | Err(_) => MeterMode::ModeNone,
    }
}

/// Whether this start's capture source is a network ingest — the third input
/// `resolve_audio_plan` takes, and the one that separates the embedded row from
/// the silence row for an otherwise identical `default`-mode request.
fn requests_network_ingest(params: &StartParams) -> bool {
    capture_intent_from_pipeline(&params.pipeline).is_ok_and(|intent| network_leg(intent).is_some())
}

#[cfg(test)]
mod tests {
    use cerastream_ipc::messages::{
        AudioConfig, AudioMode, BalancerAlgorithm, BitrateConfig, SrtConfig,
    };

    use super::*;

    fn start(pipeline: &str, audio: Option<AudioConfig>) -> StartParams {
        StartParams {
            source_orientation: None,
            orientation_owner: None,
            format_owner: None,
            locked_size: None,
            picture_shape: None,
            pipeline: pipeline.to_string(),
            srt: SrtConfig {
                host: "127.0.0.1".to_string(),
                port: 9000,
                streamid: None,
                latency_ms: 200,
                latency_max_ms: None,
                reduced_packet_size: None,
                fec: None,
                receiver_supports_fec: false,
            },
            bitrate: BitrateConfig {
                min_bitrate: 500,
                max_bitrate: 6000,
                balancer: BalancerAlgorithm::Adaptive,
            },
            input_id: None,
            codec: None,
            resolution: None,
            framerate: None,
            audio,
            video_passthrough: None,
            input_mode: None,
            composition: None,
            failover_rate_policy: None,
        }
    }

    fn audio(mode: Option<AudioMode>, device: Option<&str>) -> AudioConfig {
        AudioConfig {
            inputs: None,
            backend: None,
            mode,
            device: device.map(str::to_string),
            codec: None,
            delay_ms: None,
        }
    }

    #[test]
    fn a_named_card_takes_the_full_lease() {
        assert_eq!(
            meter_mode_for(&start(
                "test",
                Some(audio(Some(AudioMode::Device), Some("hw:CARD=usbaudio")))
            )),
            MeterMode::Device("hw:CARD=usbaudio".to_string())
        );
    }

    #[test]
    fn a_network_ingest_with_no_card_meters_its_embedded_program_audio() {
        assert_eq!(
            meter_mode_for(&start("rtmp", Some(audio(Some(AudioMode::Default), None)))),
            MeterMode::ProgramAudio
        );
        assert_eq!(
            meter_mode_for(&start("srt", None)),
            MeterMode::ProgramAudio,
            "an omitted audio block on a network source still infers embedded"
        );
    }

    /// The finding: a capture source with no card gets a SYNTHETIC silent track,
    /// which is the one thing ADR-0007 §7 says is never a real level.
    #[test]
    fn a_capture_source_with_no_card_is_the_parked_mode_none_row() {
        assert_eq!(
            meter_mode_for(&start("test", Some(audio(Some(AudioMode::Default), None)))),
            MeterMode::ModeNone
        );
        assert_eq!(
            meter_mode_for(&start("test", None)),
            MeterMode::ModeNone,
            "an omitted audio block on a capture source is silence, not embedded"
        );
    }

    #[test]
    fn mode_none_is_the_parked_row_even_with_a_card_named() {
        assert_eq!(
            meter_mode_for(&start(
                "test",
                Some(audio(Some(AudioMode::None), Some("hw:CARD=usbaudio")))
            )),
            MeterMode::ModeNone
        );
    }

    #[test]
    fn device_mode_without_a_device_never_reserves_a_card() {
        let mode = meter_mode_for(&start("test", Some(audio(Some(AudioMode::Device), None))));
        assert_eq!(mode, MeterMode::ModeNone);
        assert_eq!(mode.alsa_device(), None);
    }

    #[test]
    fn only_the_two_metered_rows_take_the_lease() {
        assert!(MeterMode::Device("hw:CARD=x".into()).takes_the_lease());
        assert!(MeterMode::ProgramAudio.takes_the_lease());
        assert!(!MeterMode::ModeNone.takes_the_lease());
    }
}
