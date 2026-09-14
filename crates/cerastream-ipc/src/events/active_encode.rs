//! The realized PROGRAM encode reported on the `status` event as `active_encode`.
//!
//! Split out of [`super`] so the status event's two realized-graph reports — the
//! egress encode here and the preview branch in [`super::preview_realized`] —
//! each live in their own module. Re-exported from `events`, so no import path
//! changed.

use serde::{Deserialize, Serialize};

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_encode_optional_fields_omit_when_absent() {
        let ae = ActiveEncode {
            codec: "h264".into(),
            resolution: "1280x720".into(),
            framerate: 30.0,
            active_input: None,
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: None,
            gop_probe_outcome: None,
            gop_probe_ms: None,
            frames_emitted: None,
            pipeline_playing: None,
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
        let back: ActiveEncode = serde_json::from_value(v).unwrap();
        assert_eq!(back, ae);
    }

    #[test]
    fn active_encode_passthrough_fields_are_additive_and_round_trip() {
        let ae = ActiveEncode {
            codec: "h265".into(),
            resolution: "1920x1080".into(),
            framerate: 30.0,
            active_input: Some("video1".into()),
            switch_targets: None,
            decoder: None,
            input_codec: Some("h265".into()),
            passthrough: Some(true),
            gop_probe_outcome: Some("eligible".into()),
            gop_probe_ms: Some(1200),
            frames_emitted: None,
            pipeline_playing: None,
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
            codec: "h264".into(),
            resolution: "1920x1080".into(),
            framerate: 30.0,
            active_input: Some("video0".into()),
            switch_targets: None,
            decoder: None,
            input_codec: None,
            passthrough: Some(false),
            gop_probe_outcome: Some("skipped".into()),
            gop_probe_ms: None,
            frames_emitted: Some(12_345),
            pipeline_playing: Some(true),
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
