//! The `reload-config` handler — the idle-safe partial-update surface.
//!
//! Extracted from the engine facade so the surface can carry settings that are
//! not bitrate/SRT/audio without pushing the facade past its pure-LOC ceiling.
//! No behaviour changed in the move.
//!
//! Every field here must be safe to set while a stream is LIVE *or* idle. That
//! is the line between this and `change-config`, which transactionally replaces
//! a running session: `reload-config` either applies immediately (bitrate, audio
//! delay) or records a persistent fact the next session build reads
//! ([`ReloadConfigParams::preview_encode`]).

use std::sync::atomic::Ordering;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{BitrateControl, ReloadConfigParams, ReloadConfigResult};

use super::encode::{
    clamp_audio_delay_ms, floor_bitrate_kbps, set_audio_delay, set_encoder_bitrate,
};
use super::pipeline::kbps_to_bps_i32;
use super::preview_encode::config_mode_from_wire;
use super::Engine;

impl Engine {
    pub(crate) fn reload_config_impl(
        &self,
        params: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        let mut applied = params.clone();
        // A bitrate-bearing reload is a NO-OP during passthrough (no encoder to
        // drive) — report it honestly rather than let the loop think it adapted.
        let mut bitrate_control = None;
        let mut reason = None;
        if let Some(bitrate) = &params.bitrate {
            let mut inner = self.inner.lock();
            if let Some(session) = inner.session.as_mut() {
                if let Some(encoder) = session.encoder.clone() {
                    if let Some(min) = bitrate.min_bitrate {
                        session.min_kbps = min;
                    }
                    if let Some(max) = bitrate.max_bitrate {
                        session
                            .max_bps
                            .store(kbps_to_bps_i32(max), Ordering::Relaxed);
                        set_encoder_bitrate(
                            &encoder,
                            session.bitrate_property,
                            session.bitrate_unit,
                            floor_bitrate_kbps(max, session.min_kbps),
                        );
                    }
                    bitrate_control = Some(BitrateControl::Encoder);
                } else {
                    bitrate_control = Some(BitrateControl::SourceFixed);
                    reason = Some("passthrough".to_string());
                }
            }
        }
        if let Some(audio) = applied.audio.as_mut() {
            // Idle-safe by design: the meter's selection policy sits above the lease,
            // so an operator changing the audio source while not streaming is exactly
            // when this must take effect (`switch-audio` is stream-only).
            if let Some(meter_device) = audio.meter_device.clone() {
                self.audio_meter.lock().set_preferred_device(meter_device);
            }
            if let Some(delay_ms) = audio.delay_ms.as_mut() {
                let clamped = clamp_audio_delay_ms(*delay_ms);
                let inner = self.inner.lock();
                if let Some(session) = inner.session.as_ref() {
                    set_audio_delay(&session.pipeline, clamped);
                }
                *delay_ms = clamped;
            }
        }
        // The authoritative preview-encoder fact, WRITTEN — not echoed. A live
        // session keeps the encoder it was built with (the graph fixes it); the
        // next session build reads this.
        if let Some(mode) = params.preview_encode {
            self.cfg.lock().preview.preview_encode = config_mode_from_wire(mode);
        }
        Ok(ReloadConfigResult {
            applied,
            bitrate_control,
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use cerastream_core::config::Config;
    use cerastream_hal::HardwareKind;
    use cerastream_ipc::messages::ReloadBitrate;

    use super::*;

    #[test]
    #[ignore = "todo 8: F2 must reject the proposed complete bitrate pair"]
    fn inverted_partial_bitrate_bounds_are_rejected_before_session_mutation() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let params = ReloadConfigParams {
            bitrate: Some(ReloadBitrate {
                min_bitrate: Some(6_000),
                max_bitrate: Some(500),
                balancer: None,
            }),
            ..ReloadConfigParams::default()
        };

        assert!(matches!(
            engine.reload_config_impl(params),
            Err(EngineError::ParamsInvalid(_))
        ));
    }
}
