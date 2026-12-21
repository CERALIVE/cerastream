//! The realized PROGRAM encode reported on the `status` event as `active_encode`.
//!
//! Split out of [`super`] so the status event's two realized-graph reports — the
//! egress encode here and the preview branch in [`super::preview_realized`] —
//! each live in their own module. Re-exported from `events`, so no import path
//! changed.

use serde::{Deserialize, Serialize};

use super::CaptureStatus;

/// The engine's RESOLVED runtime encode state (`activeEncodeSchema`), reported on
/// the `status` event as `active_encode`. Additive (0.4.0): the engine is the
/// reporter of record — this is the encode actually running (realized graph), not
/// the requested params. `decoder` names the runtime-selected decode element for a
/// compressed capture (observability); both `active_input` and `decoder` are
/// optional. Absent on a legacy emitter or a bare state-only heartbeat.
///
/// This describes the EGRESS encode only. The preview branch's encoder is a
/// separate realized fact on the same event — see
/// [`PreviewEncoderRealized`](super::PreviewEncoderRealized).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveEncode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_shape: Option<crate::messages::PictureShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// The egress codec actually encoding (e.g. `"h264"`, `"h265"`).
    pub codec: String,
    /// The resolution in effect as `"WxH"` pixels (e.g. `"1920x1080"`).
    pub resolution: String,
    /// The framerate in effect, in fps (e.g. `29.97`).
    pub framerate: f64,
    /// The active input id feeding the encode, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_input: Option<String>,
    /// Schema 0.18.0: absent means unknown/legacy; empty means no switch targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_targets: Option<Vec<crate::session_switch::SessionSwitchTarget>>,
    /// The runtime-selected decode element for a compressed capture, when transcoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    /// The incoming (pre-decode) media codec token of the source feeding this
    /// encode: `"h264"`, `"h265"`, or `"mjpeg"`. Populated for a compressed
    /// capture (the static input-kind mapping) or a network leg (from the
    /// demuxed / pre-decode caps, resolved at pad-link time). Absent for a raw
    /// capture, or while a network leg's caps have not yet resolved. Distinct
    /// from `decoder` (the runtime GStreamer decode *element* name) — this is a
    /// clean codec token, and the two fields coexist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_codec: Option<String>,
    /// Additive (0.5.0): `Some(true)` when the session is a same-codec PASSTHROUGH
    /// graph (no decode/re-encode — `codec == input_codec`, no `decoder`). Absent
    /// or `Some(false)` on the transcode path. CeraUI switches on this to surface
    /// "camera controls bitrate" and disable the bitrate slider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passthrough: Option<bool>,
    /// Schema 0.22.0: why this session selected its route. Open token vocabulary;
    /// known values are listed in [`crate::constants::ROUTE_REASONS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_reason: Option<String>,
    /// Additive (0.5.0): the outcome of the GOP preflight probe that gated
    /// passthrough eligibility — `"eligible"`, `"ineligible"` (`gop-too-long`),
    /// `"unknown"` (`gop-unknown`), or `"skipped"` (`off` / transcode). Absent on
    /// a legacy emitter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_probe_outcome: Option<String>,
    /// Additive (0.5.0): the wall-clock duration of the GOP preflight probe in
    /// milliseconds, when a probe was run; absent when it was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_probe_ms: Option<u64>,
    /// Additive (0.7.0): the session's cumulative frame-production counter — the
    /// monotonic count of egress buffers pushed through the program appsink
    /// ([`crate`]-external `FrameLiveness`). A consumer detects "frames advancing"
    /// by observing this value INCREASE across two consecutive `status`
    /// heartbeats; a flat counter across the freshness window means the encode has
    /// stalled (zombie-encode) even while the process is alive and the SRT link is
    /// up. Absent on a legacy emitter or a bare state-only heartbeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_emitted: Option<u64>,
    /// Additive (0.7.0): whether the session pipeline is currently in the
    /// GStreamer PLAYING state. `Some(false)` while an in-process reconnect has the
    /// pipeline paused/NULL; combined with a flat `frames_emitted` it is the
    /// truthful "not advancing" signal a health consumer renders as degraded.
    /// Absent on a legacy emitter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_playing: Option<bool>,
    /// Additive (0.20.0): the program encoder's cumulative count of bounded MPP
    /// context restarts for THIS session, read from the Rockchip element's own
    /// read-only `encoder-restarts` property. It counts every cause — timeouts,
    /// other runtime MPP errors, and kernel-attributed hardware faults alike —
    /// and the engine emits a warning log line whenever it rises.
    ///
    /// Absent means the question was not asked, NOT that the answer was zero: a
    /// passthrough session has no encoder, a software encoder has no such
    /// property, and a Rockchip plugin predating the counter exposes none.
    /// `Some(0)` is the positive claim "this encoder has not restarted".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_restarts: Option<u64>,
    /// Additive (0.20.0): the kernel-attributed subset of
    /// [`Self::encoder_restarts`] — RKVENC task errors the kernel blamed on this
    /// element's own MPP sessions (`kernel-faults`).
    ///
    /// `Some(0)` is deliberately WEAK evidence: the plugin's fault bridge is
    /// opt-in (`GST_MPP_FAULT_BRIDGE=1`) and ships off, so on a normal image this
    /// reads `0` whether or not hardware faulted. Treat a rise in
    /// `encoder_restarts` as the signal and this as the attribution when armed;
    /// never read a zero here as "the hardware is fine".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_faults: Option<u64>,
    /// Additive (0.20.0): cumulative age-triggered RAM backlog discards in this
    /// session, including passthrough. Reconnect preserves it; session replacement
    /// resets it. Counts decisions, not outages, dropped frames, or lost seconds.
    /// Absent means unreported/legacy; zero means no such decision was observed,
    /// not loss-free delivery. Capacity eviction and disk-spool drops are excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_to_live: Option<u64>,
    /// Additive (0.21.0): session capture health; absent on legacy emitters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureStatus>,
}

impl ActiveEncode {
    /// An `ActiveEncode` carrying only the three facts every report must state,
    /// with every optional field absent — the base for a `..` struct update.
    ///
    /// Deliberately NOT a `Default` impl: `ActiveEncode::default()` would be a
    /// publishable value claiming an empty codec at an empty resolution, and the
    /// whole struct's contract is that absence means "not known" rather than a
    /// fabricated reading. Requiring the three mandatory fields makes that
    /// unrepresentable, and lets an additive field cost one line in the type
    /// instead of one line at every construction site.
    #[must_use]
    pub fn new(codec: String, resolution: String, framerate: f64) -> Self {
        Self {
            picture_shape: None,
            tier: None,
            codec,
            resolution,
            framerate,
            active_input: None,
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: None,
            route_reason: None,
            gop_probe_outcome: None,
            gop_probe_ms: None,
            frames_emitted: None,
            pipeline_playing: None,
            encoder_restarts: None,
            kernel_faults: None,
            skip_to_live: None,
            capture: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_encode_optional_fields_omit_when_absent() {
        let ae = ActiveEncode {
            picture_shape: None,
            tier: None,
            codec: "h264".into(),
            resolution: "1280x720".into(),
            framerate: 30.0,
            active_input: None,
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: None,
            gop_probe_outcome: None,
            route_reason: None,
            gop_probe_ms: None,
            frames_emitted: None,
            pipeline_playing: None,
            encoder_restarts: None,
            kernel_faults: None,
            skip_to_live: None,
            capture: None,
        };
        let v = serde_json::to_value(&ae).unwrap();
        assert!(v.get("active_input").is_none());
        assert!(v.get("decoder").is_none());
        assert!(v.get("input_codec").is_none());
        assert!(v.get("passthrough").is_none());
        assert!(v.get("gop_probe_outcome").is_none());
        assert!(v.get("gop_probe_ms").is_none());
        assert!(v.get("frames_emitted").is_none());
        assert!(v.get("pipeline_playing").is_none());
        assert!(v.get("encoder_restarts").is_none());
        assert!(v.get("kernel_faults").is_none());
        let back: ActiveEncode = serde_json::from_value(v).unwrap();
        assert_eq!(back, ae);
    }

    #[test]
    fn encoder_health_counters_are_additive_and_absent_is_not_zero() {
        let ae = ActiveEncode {
            picture_shape: None,
            tier: None,
            codec: "h265".into(),
            resolution: "3840x2160".into(),
            framerate: 59.94,
            active_input: Some("video0".into()),
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: Some(false),
            route_reason: None,
            gop_probe_outcome: Some("skipped".into()),
            gop_probe_ms: None,
            frames_emitted: Some(7_110),
            pipeline_playing: Some(true),
            encoder_restarts: Some(1),
            kernel_faults: Some(4),
            skip_to_live: None,
            capture: None,
        };
        let v = serde_json::to_value(&ae).unwrap();
        assert_eq!(v["encoder_restarts"], 1);
        assert_eq!(v["kernel_faults"], 4);
        let back: ActiveEncode = serde_json::from_value(v).unwrap();
        assert_eq!(back, ae, "0.20.0 encoder-health counters round-trip");

        let legacy = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0
        });
        let decoded: ActiveEncode = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            decoded.encoder_restarts, None,
            "a legacy emitter reports UNKNOWN, which must never decode as zero restarts"
        );
        assert_eq!(decoded.kernel_faults, None);

        let armed_and_clean = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0,
            "encoder_restarts": 0, "kernel_faults": 0
        });
        let decoded: ActiveEncode = serde_json::from_value(armed_and_clean).unwrap();
        assert_eq!(
            decoded.encoder_restarts,
            Some(0),
            "an explicit zero is a positive claim and stays distinguishable from absence"
        );
    }

    #[test]
    fn active_encode_passthrough_fields_are_additive_and_round_trip() {
        let ae = ActiveEncode {
            picture_shape: None,
            tier: None,
            codec: "h265".into(),
            resolution: "1920x1080".into(),
            framerate: 30.0,
            active_input: Some("video1".into()),
            switch_targets: None,
            decoder: None,
            input_codec: Some("h265".into()),
            passthrough: Some(true),
            route_reason: None,
            gop_probe_outcome: Some("eligible".into()),
            gop_probe_ms: Some(1200),
            frames_emitted: None,
            pipeline_playing: None,
            encoder_restarts: None,
            kernel_faults: None,
            skip_to_live: None,
            capture: None,
        };
        let v = serde_json::to_value(&ae).unwrap();
        assert_eq!(v["passthrough"], true);
        assert_eq!(v["gop_probe_outcome"], "eligible");
        assert_eq!(v["gop_probe_ms"], 1200);
        assert!(
            v.get("decoder").is_none(),
            "passthrough carries no decode element"
        );
        let back: ActiveEncode = serde_json::from_value(v).unwrap();
        assert_eq!(back, ae);

        let legacy = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0
        });
        let decoded: ActiveEncode = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.passthrough, None);
        assert_eq!(decoded.gop_probe_outcome, None);
        assert_eq!(decoded.gop_probe_ms, None);
        assert_eq!(decoded.frames_emitted, None);
        assert_eq!(decoded.pipeline_playing, None);
    }

    #[test]
    fn active_encode_liveness_fields_are_additive_and_round_trip() {
        let ae = ActiveEncode {
            picture_shape: None,
            tier: None,
            codec: "h264".into(),
            resolution: "1920x1080".into(),
            framerate: 30.0,
            active_input: Some("video0".into()),
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: Some(false),
            gop_probe_outcome: Some("skipped".into()),
            route_reason: None,
            gop_probe_ms: None,
            frames_emitted: Some(12_345),
            pipeline_playing: Some(true),
            encoder_restarts: None,
            kernel_faults: None,
            skip_to_live: None,
            capture: None,
        };
        let v = serde_json::to_value(&ae).unwrap();
        assert_eq!(v["frames_emitted"], 12_345);
        assert_eq!(v["pipeline_playing"], true);
        let back: ActiveEncode = serde_json::from_value(v).unwrap();
        assert_eq!(back, ae, "0.7.0 liveness fields round-trip");

        let legacy = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0
        });
        let decoded: ActiveEncode = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.frames_emitted, None);
        assert_eq!(decoded.pipeline_playing, None);
    }
}
