//! What a live [`Session`] tells the outside world about itself: the resolved
//! `active_encode` block every session-bearing `Status` carries, and the sample
//! the config-change outcome gate reads.
//!
//! Split out of the engine facade so both readers of session state sit together
//! and the facade stays inside its pure-LOC ceiling. No behaviour change.

use std::sync::atomic::Ordering;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_ipc::events::{ActiveEncode, PreviewEncoderRealized};

use super::change_policy::GateSample;
use super::{Session, SessionMode};

impl Session {
    pub(crate) fn leg_pad(&self, id: &str) -> Option<&gst::Pad> {
        self.legs.iter().find(|l| l.id == id).map(|l| &l.sink_pad)
    }

    /// Whether this session is a same-codec passthrough graph (no encoder/switch).
    pub(crate) fn is_passthrough(&self) -> bool {
        self.mode == SessionMode::Passthrough
    }

    /// The session's RESOLVED runtime encode state for `active_encode` reporting:
    /// the realized codec/resolution/framerate (never the requested params), the
    /// current `active` input, and the transcode decoder when present. Every
    /// session-bearing `Status` carries this (the engine is the reporter of record).
    pub(crate) fn active_encode(&self) -> ActiveEncode {
        ActiveEncode {
            codec: self.encode_codec.clone(),
            resolution: self.encode_resolution.clone(),
            framerate: self.encode_framerate,
            active_input: Some(self.active.clone()),
            switch_targets: Some(self.switch_targets()),
            decoder: self.encode_decoder.clone(),
            input_codec: self.input_codec.lock().clone(),
            passthrough: Some(self.is_passthrough()),
            gop_probe_outcome: Some(self.gop_probe_outcome.to_string()),
            gop_probe_ms: self.gop_probe_ms,
            frames_emitted: Some(self.produced.load(Ordering::Relaxed)),
            pipeline_playing: Some(self.is_producing()),
        }
    }

    /// What this session's PREVIEW branch resolved its encoder to, for the
    /// `preview_encoder_realized` status field. Read from the resolution recorded
    /// when THIS session's graph was built — never from
    /// `Engine::preview_encode_resolution()`, which answers for the next session
    /// and would report a mid-stream `reload-config` as if it were already live.
    pub(crate) fn preview_encoder_realized(&self) -> Option<PreviewEncoderRealized> {
        self.preview_encode.realized()
    }

    /// `pipeline_playing` means "this pipeline is PRODUCING", not "its elements
    /// are in the PLAYING state" (ADR-0009 §9.2).
    ///
    /// A `FlowError::Error` pauses the streaming task and posts a bus ERROR but
    /// does NOT change element state, so `current_state()` alone reported `true`
    /// on a functionally dead pipeline while `frames_emitted` silently stopped —
    /// the operator's one "is it alive?" flag lying at exactly the moment it
    /// matters. It is now the same predicate `watchdog_healthy()` uses, so the two
    /// surfaces can never disagree.
    fn is_producing(&self) -> bool {
        self.pipeline.current_state() == gst::State::Playing
            && self
                .liveness
                .advancing_at(self.origin.elapsed().as_millis() as u64)
    }

    /// The gate sample this session currently presents (Todo 9): whether it is
    /// PLAYING, how many frames it has produced, and whether its egress links are
    /// down. Read by the config-change outcome gate and by known-good promotion.
    pub(crate) fn gate_sample(&self) -> GateSample {
        GateSample {
            playing: self.pipeline.current_state() == gst::State::Playing,
            frames: self.produced.load(Ordering::Relaxed),
            egress_frames: self.liveness.count(),
            links_down: self.spool.as_ref().is_some_and(|s| s.is_engaged())
                || self.reconnect_request.load(Ordering::Relaxed),
        }
    }
}
