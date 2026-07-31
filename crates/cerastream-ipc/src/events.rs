//! Server → client `event` notification payloads (schema.md "Events").
//!
//! Each event is the inner `params` of an `rpcEventSchema`: `{ type, seq, … }`.
//! `type` discriminates; `seq` is a per-type monotonic counter assigned by the
//! [`crate::EventBus`]. These mirror the discriminated union in
//! `bindings/typescript/src/events.ts`.

use serde::{Deserialize, Serialize};

use crate::error::{ProcessErrorCode, ProcessErrorSource};
use crate::messages::{
    CaptureDevice, ConfigChangePhase, EventTopic, InputMode, MediaClass, StreamState,
};

#[cfg(doc)]
use crate::messages::REASON_TEARDOWN_TIMEOUT;

// Re-exported so the stable path `cerastream_ipc::events::{MeterOwner, …}` still
// resolves after the audio-level wire types moved to `crate::audio_level`.
pub use crate::audio_level::{
    MeterOwner, MeterSourceIdentity, MeterUnavailableReason, AUDIO_LEVEL_FLOOR_DB,
};

/// A `device` hotplug change direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceChange {
    Added,
    Removed,
}

/// The engine's RESOLVED runtime encode state (`activeEncodeSchema`), reported on
/// the `status` event as `active_encode`. Additive (0.4.0): the engine is the
/// reporter of record — this is the encode actually running (realized graph), not
/// the requested params. `decoder` names the runtime-selected decode element for a
/// compressed capture (observability); both `active_input` and `decoder` are
/// optional. Absent on a legacy emitter or a bare state-only heartbeat.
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

/// The inner `params` of an `event` notification — one variant per topic,
/// internally tagged by `type` (mirrors `eventParamsSchema`). The `seq` field is
/// assigned at publish time by the [`crate::EventBus`]; constructors below take
/// the topic-specific fields and the bus fills `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Event {
    /// Stream state change + heartbeat. The trailing fields are additive: the
    /// egress-spool telemetry (Task 32) is absent on a plain heartbeat and present
    /// only on a spool engage/drain transition or disk-usage warning;
    /// `active_profile` (srt-receive-profiles) reports the profile/config the
    /// stream is running under and is absent on legacy emitters.
    Status {
        seq: u64,
        state: StreamState,
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_input: Option<String>,
        /// The active SRT receive profile / config the stream is running under
        /// (the `pipeline`/profile name `start` was called with). Absent on a
        /// legacy emitter or a bare state-only heartbeat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_profile: Option<String>,
        /// `true` while buffering to `/data` (all links down); `false` on drain.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        buffering: Option<bool>,
        /// Bytes currently held in the spool ring.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spooled_bytes: Option<u64>,
        /// Remaining spool headroom on `/data` (effective budget − spooled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_headroom_bytes: Option<u64>,
        /// `true` when spool usage crossed the disk-usage warning threshold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_warning: Option<bool>,
        /// Additive (0.4.0): the engine's resolved runtime encode state (codec,
        /// resolution, framerate, active input, decoder). Absent on a legacy
        /// emitter or a bare state-only heartbeat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_encode: Option<ActiveEncode>,
    },
    /// Active input changed (manual or failover). `media_class` is additive
    /// (absent on legacy video-only emitters); a `switch-audio` switch sets it to
    /// `audio` so subscribers can tell an audio program switch from a video one.
    Switch {
        seq: u64,
        active_input: String,
        mode: InputMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_class: Option<MediaClass>,
    },
    /// `GstDeviceMonitor` hotplug.
    Device {
        seq: u64,
        change: DeviceChange,
        device: CaptureDevice,
    },
    /// Adaptive controller adjusted the encode bitrate.
    Bitrate {
        seq: u64,
        current_bitrate: u32,
        max_bitrate: u32,
    },
    /// Periodic transport stats.
    SrtStats {
        seq: u64,
        rtt_ms: f64,
        send_buffer: i64,
        pkt_loss: f64,
    },
    /// Runtime error (replaces stderr scraping). Tier-2 `code`; the engine reports
    /// facts, CeraUI decides what to show.
    Error {
        seq: u64,
        code: ProcessErrorCode,
        source: ProcessErrorSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Additive (0.11.0): the degraded input is the operator's OWN selection,
        /// so the stream will not move itself and only they can pick another —
        /// a materially different operator response than a degraded non-selected
        /// input, and one a consumer must branch on rather than string-match.
        /// Omitted from the wire when `false`, so 0.10.0 peers are unaffected.
        #[serde(default, skip_serializing_if = "crate::messages::is_false")]
        selected: bool,
    },
    /// Preview session lifecycle.
    Preview {
        seq: u64,
        session_id: String,
        phase: String,
    },
    /// Always-on audio level meter (ADR-0007). Either a real per-channel level
    /// from the current owner, or (`unavailable: true`) a typed marker for a
    /// handoff gap or a degenerate `audio.mode` — never a fabricated level. The
    /// two shapes are distinguished by `unavailable`: a level event carries
    /// `source`/`channels`/`rms_db`/`peak_db`/`floor_db` and omits `unavailable`;
    /// an unavailable event carries `unavailable: true` + `reason` and omits the
    /// level fields.
    AudioLevel {
        seq: u64,
        /// The sampling owner + its stable identity; absent on an unavailable event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<MeterSourceIdentity>,
        /// Channel count; absent on an unavailable event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u8>,
        /// Per-channel RMS in dBFS (`<= 0`); digital silence is the `floor_db`
        /// sentinel. Absent on an unavailable event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rms_db: Option<Vec<f64>>,
        /// Per-channel peak in dBFS (`<= 0`); silence is the `floor_db` sentinel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peak_db: Option<Vec<f64>>,
        /// The floor sentinel a consumer maps back to "silence" (`-1e6`, since JSON
        /// has no `-Infinity`). Absent on an unavailable event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        floor_db: Option<f64>,
        /// `Some(true)` on an unavailable event; absent (never `false`) on a level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unavailable: Option<bool>,
        /// Why no real level is present; set only on an unavailable event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<MeterUnavailableReason>,
    },
    /// Transactional live config change (Todo 9): one `applying` at entry, then
    /// exactly ONE terminal phase for the same `attempt_id`. A terminal phase is
    /// published only after the outcome gate resolved, so `applied` means
    /// "PLAYING and frames actually advancing", never merely "PLAYING".
    /// [`StreamState`] is unchanged — this is a transaction over the live stream.
    ConfigChange {
        seq: u64,
        /// Correlates every phase of one attempt (also echoed on the RPC result).
        attempt_id: String,
        phase: ConfigChangePhase,
        /// Machine-stable failure reason on a non-`applied` phase;
        /// [`REASON_TEARDOWN_TIMEOUT`] marks the terminal supervisor escalation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl Event {
    /// A plain `Status` heartbeat: no egress-spool telemetry. `seq` is filled by
    /// the bus at publish time.
    #[must_use]
    pub fn status(state: StreamState, streaming: bool, active_input: Option<String>) -> Self {
        Self::Status {
            seq: 0,
            state,
            streaming,
            active_input,
            active_profile: None,
            buffering: None,
            spooled_bytes: None,
            data_headroom_bytes: None,
            disk_warning: None,
            active_encode: None,
        }
    }

    /// A `Status` heartbeat that also reports the currently-active profile/config
    /// (the `pipeline`/profile name the stream was started with), in addition to
    /// the optional active input. `seq` is filled by the bus at publish time;
    /// `active_profile` is additive (a plain [`Self::status`] omits it).
    #[must_use]
    pub fn status_with_profile(
        state: StreamState,
        streaming: bool,
        active_input: Option<String>,
        active_profile: Option<String>,
    ) -> Self {
        Self::Status {
            seq: 0,
            state,
            streaming,
            active_input,
            active_profile,
            buffering: None,
            spooled_bytes: None,
            data_headroom_bytes: None,
            disk_warning: None,
            active_encode: None,
        }
    }

    /// A `Status` carrying egress-spool buffering telemetry (Task 32): the
    /// engage/drain transition plus the disk-usage warning. `seq` is filled by
    /// the bus at publish time.
    #[must_use]
    pub fn buffering_status(
        buffering: bool,
        spooled_bytes: u64,
        data_headroom_bytes: u64,
        disk_warning: bool,
    ) -> Self {
        Self::Status {
            seq: 0,
            state: StreamState::Streaming,
            streaming: true,
            active_input: None,
            active_profile: None,
            buffering: Some(buffering),
            spooled_bytes: Some(spooled_bytes),
            data_headroom_bytes: Some(data_headroom_bytes),
            disk_warning: Some(disk_warning),
            active_encode: None,
        }
    }

    /// One phase of a `change-config` transaction. `seq` is filled by the bus at
    /// publish time; `reason` is absent on `applying`/`applied`.
    #[must_use]
    pub fn config_change(
        attempt_id: impl Into<String>,
        phase: ConfigChangePhase,
        reason: Option<String>,
    ) -> Self {
        Self::ConfigChange {
            seq: 0,
            attempt_id: attempt_id.into(),
            phase,
            reason,
        }
    }

    /// The topic this event belongs to (its `type` discriminant), used for
    /// per-topic `seq` assignment and subscription filtering.
    #[must_use]
    pub fn topic(&self) -> EventTopic {
        match self {
            Self::Status { .. } => EventTopic::Status,
            Self::Switch { .. } => EventTopic::Switch,
            Self::Device { .. } => EventTopic::Device,
            Self::Bitrate { .. } => EventTopic::Bitrate,
            Self::SrtStats { .. } => EventTopic::SrtStats,
            Self::Error { .. } => EventTopic::Error,
            Self::Preview { .. } => EventTopic::Preview,
            Self::AudioLevel { .. } => EventTopic::AudioLevel,
            Self::ConfigChange { .. } => EventTopic::ConfigChange,
        }
    }

    /// The `seq` carried by this event.
    #[must_use]
    pub fn seq(&self) -> u64 {
        match self {
            Self::Status { seq, .. }
            | Self::Switch { seq, .. }
            | Self::Device { seq, .. }
            | Self::Bitrate { seq, .. }
            | Self::SrtStats { seq, .. }
            | Self::Error { seq, .. }
            | Self::Preview { seq, .. }
            | Self::AudioLevel { seq, .. }
            | Self::ConfigChange { seq, .. } => *seq,
        }
    }

    /// Overwrite the `seq` (called by the bus at publish time).
    pub(crate) fn set_seq(&mut self, value: u64) {
        match self {
            Self::Status { seq, .. }
            | Self::Switch { seq, .. }
            | Self::Device { seq, .. }
            | Self::Bitrate { seq, .. }
            | Self::SrtStats { seq, .. }
            | Self::Error { seq, .. }
            | Self::Preview { seq, .. }
            | Self::AudioLevel { seq, .. }
            | Self::ConfigChange { seq, .. } => *seq = value,
        }
    }
}

/// A full `event` envelope: `{ jsonrpc:"2.0", method:"event", params }`
/// (mirrors `cerastreamEventSchema`). This is what is written to the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub jsonrpc: crate::protocol::JsonRpcV2,
    pub method: EventMethod,
    pub params: Event,
}

/// The literal `"event"` method tag for notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventMethod {
    Event,
}

impl EventEnvelope {
    /// Wrap an [`Event`] in its JSON-RPC notification envelope.
    #[must_use]
    pub fn new(params: Event) -> Self {
        Self {
            jsonrpc: crate::protocol::JsonRpcV2,
            method: EventMethod::Event,
            params,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_event_serializes_with_type_tag() {
        let mut ev = Event::status(StreamState::Streaming, true, Some("video0".into()));
        ev.set_seq(1);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "status");
        assert_eq!(v["seq"], 1);
        assert_eq!(v["state"], "streaming");
        assert_eq!(v["streaming"], true);
        assert_eq!(v["active_input"], "video0");
        // A plain heartbeat carries none of the additive buffering keys.
        assert!(v.get("buffering").is_none());
        assert!(v.get("spooled_bytes").is_none());
        assert!(v.get("data_headroom_bytes").is_none());
        assert!(v.get("disk_warning").is_none());
    }

    #[test]
    fn buffering_status_carries_spool_telemetry() {
        let mut ev = Event::buffering_status(true, 4096, 1_073_741_824, false);
        ev.set_seq(11);
        assert_eq!(ev.topic(), EventTopic::Status);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "status");
        assert_eq!(v["state"], "streaming");
        assert_eq!(v["streaming"], true);
        assert_eq!(v["buffering"], true);
        assert_eq!(v["spooled_bytes"], 4096);
        assert_eq!(v["data_headroom_bytes"], 1_073_741_824_u64);
        assert_eq!(v["disk_warning"], false);
    }

    #[test]
    fn status_buffering_fields_are_additive_and_back_compat() {
        // A legacy status without the buffering keys decodes with them all None.
        let legacy = json!({
            "type": "status", "seq": 1, "state": "streaming", "streaming": true
        });
        let decoded: Event = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            Event::Status {
                buffering: None,
                spooled_bytes: None,
                data_headroom_bytes: None,
                disk_warning: None,
                ..
            }
        ));
        // None must not serialize, so legacy heartbeat bytes are preserved.
        let reencoded = serde_json::to_value(&decoded).unwrap();
        assert!(reencoded.get("buffering").is_none());
        assert!(reencoded.get("spooled_bytes").is_none());

        // A buffering status round-trips its telemetry intact.
        let buffering = Event::buffering_status(true, 8192, 512, true);
        let wire = serde_json::to_string(&buffering).unwrap();
        let back: Event = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, buffering);
    }

    #[test]
    fn status_active_profile_is_additive_and_back_compat() {
        // A plain heartbeat omits active_profile (skip_serializing_if), so a
        // legacy consumer sees byte-identical state-only status.
        let plain = Event::status(StreamState::Streaming, true, Some("video0".into()));
        let v = serde_json::to_value(&plain).unwrap();
        assert!(
            v.get("active_profile").is_none(),
            "absent active_profile must not serialize"
        );

        // A profile-carrying status reports it and round-trips.
        let mut ev =
            Event::status_with_profile(StreamState::Streaming, true, None, Some("balanced".into()));
        ev.set_seq(7);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "status");
        assert_eq!(v["active_profile"], "balanced");
        assert!(v.get("active_input").is_none());
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev, "active_profile round-trips");

        // A legacy status without active_profile decodes with None.
        let legacy = json!({ "type": "status", "seq": 1, "state": "streaming", "streaming": true });
        let decoded: Event = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            Event::Status {
                active_profile: None,
                ..
            }
        ));
    }

    #[test]
    fn status_active_encode_is_additive_and_back_compat() {
        let plain = Event::status(StreamState::Streaming, true, Some("video0".into()));
        let v = serde_json::to_value(&plain).unwrap();
        assert!(
            v.get("active_encode").is_none(),
            "absent active_encode must not serialize"
        );

        let legacy = json!({ "type": "status", "seq": 1, "state": "streaming", "streaming": true });
        let decoded: Event = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            Event::Status {
                active_encode: None,
                ..
            }
        ));

        let mut ev = Event::status(StreamState::Streaming, true, Some("video0".into()));
        if let Event::Status {
            ref mut active_encode,
            ..
        } = ev
        {
            *active_encode = Some(ActiveEncode {
                codec: "h265".into(),
                resolution: "1920x1080".into(),
                framerate: 29.97,
                active_input: Some("video0".into()),
                decoder: Some("mppvideodec".into()),
                input_codec: Some("h264".into()),
                passthrough: None,
                gop_probe_outcome: None,
                gop_probe_ms: None,
                frames_emitted: None,
                pipeline_playing: None,
            });
        }
        ev.set_seq(3);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["active_encode"]["codec"], "h265");
        assert_eq!(v["active_encode"]["resolution"], "1920x1080");
        assert_eq!(v["active_encode"]["framerate"], 29.97);
        assert_eq!(v["active_encode"]["active_input"], "video0");
        assert_eq!(v["active_encode"]["decoder"], "mppvideodec");
        assert_eq!(v["active_encode"]["input_codec"], "h264");
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev, "active_encode round-trips");
    }

    #[test]
    fn active_encode_optional_fields_omit_when_absent() {
        let ae = ActiveEncode {
            codec: "h264".into(),
            resolution: "1280x720".into(),
            framerate: 30.0,
            active_input: None,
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

    #[test]
    fn srt_stats_event_uses_kebab_type() {
        let ev = Event::SrtStats {
            seq: 5,
            rtt_ms: 38.5,
            send_buffer: 1200,
            pkt_loss: 0.01,
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "srt-stats");
        assert_eq!(ev.topic(), EventTopic::SrtStats);
    }

    #[test]
    fn error_event_carries_tier2_code_and_source() {
        let ev = Event::Error {
            seq: 6,
            code: ProcessErrorCode::SrtConnectFailed,
            source: ProcessErrorSource::Engine,
            reason: Some("connection timed out".into()),
            selected: false,
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["code"], "srt_connect_failed");
        assert_eq!(v["source"], "engine");
        assert_eq!(v["reason"], "connection timed out");
        assert!(
            v.get("selected").is_none(),
            "an ordinary error stays byte-identical for a 0.10.0 consumer"
        );
    }

    #[test]
    fn a_degraded_selection_is_flagged_rather_than_described() {
        let ev = Event::Error {
            seq: 7,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some("selected capture input 'hdmi' unavailable".into()),
            selected: true,
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["selected"], true);

        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn an_absent_selected_deserializes_as_not_the_selection() {
        let back: Event = serde_json::from_value(serde_json::json!({
            "type": "error",
            "seq": 8,
            "code": "capture_video_error",
            "source": "engine",
            "reason": "capture input 'usb1' unavailable (device vanished mid-stream)",
        }))
        .unwrap();
        assert!(matches!(
            back,
            Event::Error {
                selected: false,
                ..
            }
        ));
    }

    #[test]
    fn full_envelope_round_trips() {
        let mut status = Event::status(StreamState::Idle, false, None);
        status.set_seq(9);
        let env = EventEnvelope::new(status);
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["method"], "event");
        assert_eq!(v["params"]["type"], "status");
        // active_input omitted when None.
        assert!(v["params"].get("active_input").is_none());

        let back: EventEnvelope = serde_json::from_value(v).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn switch_event_media_class_is_additive() {
        let legacy = json!({
            "type": "switch", "seq": 2, "active_input": "video1", "mode": "auto"
        });
        let decoded: Event = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            Event::Switch {
                media_class: None,
                ..
            }
        ));
        let reencoded = serde_json::to_value(&decoded).unwrap();
        assert!(
            reencoded.get("media_class").is_none(),
            "absent media_class must not serialize"
        );

        let audio = Event::Switch {
            seq: 3,
            active_input: "audio0".into(),
            mode: InputMode::Manual,
            reason: Some("manual".into()),
            media_class: Some(MediaClass::Audio),
        };
        let v = serde_json::to_value(&audio).unwrap();
        assert_eq!(v["media_class"], "audio");
    }

    #[test]
    fn config_change_event_uses_kebab_type_and_snake_case_phase() {
        let mut ev = Event::config_change("cc-1", ConfigChangePhase::Applying, None);
        ev.set_seq(4);
        assert_eq!(ev.topic(), EventTopic::ConfigChange);
        assert_eq!(ev.seq(), 4);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "config-change");
        assert_eq!(v["attempt_id"], "cc-1");
        assert_eq!(v["phase"], "applying");
        assert!(
            v.get("reason").is_none(),
            "absent reason must not serialize"
        );
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn config_change_terminal_phases_carry_a_reason() {
        let ev = Event::config_change(
            "cc-7",
            ConfigChangePhase::RollbackFailed,
            Some("teardown_timeout".into()),
        );
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["phase"], "rollback_failed");
        assert_eq!(v["reason"], "teardown_timeout");

        let reverted = Event::config_change(
            "cc-7",
            ConfigChangePhase::Reverted,
            Some("gate_timeout".into()),
        );
        let v = serde_json::to_value(&reverted).unwrap();
        assert_eq!(v["type"], "config-change");
        assert_eq!(v["phase"], "reverted");
    }

    #[test]
    fn set_seq_overwrites_any_variant() {
        let mut ev = Event::Device {
            seq: 0,
            change: DeviceChange::Added,
            device: CaptureDevice {
                input_id: "video1".into(),
                device_path: "/dev/video1".into(),
                display_name: "USB Capture".into(),
                media_class: crate::messages::MediaClass::Video,
                caps: None,
                kind: None,
                modes: None,
                alsa_card_id: None,
                product_name: None,
                transport: None,
                stable_id: None,
                physical_group_id: None,
                hardware_serial: None,
            },
        };
        ev.set_seq(42);
        assert_eq!(ev.seq(), 42);
        // device fixture sanity
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["change"], "added");
        assert_eq!(v["device"]["device_path"], "/dev/video1");
        // device-monitor json("added"/"removed")
        let _ = json!({});
    }
}
