//! Server → client `event` notification payloads (schema.md "Events").
//!
//! Each event is the inner `params` of an `rpcEventSchema`: `{ type, seq, … }`.
//! `type` discriminates; `seq` is a per-type monotonic counter assigned by the
//! [`crate::EventBus`].
//! Contract: `docs/adr/schema.md`. CeraUI mirrors it in Zod:
//! <https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream>.

use serde::{Deserialize, Serialize};

use crate::error::{CaptureCause, ProcessErrorCode, ProcessErrorSource};
use crate::messages::{
    CaptureDevice, ConfigChangePhase, EventTopic, InputMode, MediaClass, StreamState,
};
use crate::start_attempt::StartAttemptId;

#[cfg(doc)]
use crate::messages::REASON_TEARDOWN_TIMEOUT;

mod active_encode;
mod capture_status;
mod preview_realized;

pub use active_encode::ActiveEncode;
pub use capture_status::{
    ActiveSourceMode, CaptureState, CaptureStatus, CaptureSuspension, CaptureTransition,
    DegradedInput, FailoverRatePolicy, RetimeCounters, SuspensionKind, TransitionKind,
};
pub use preview_realized::PreviewEncoderRealized;

// Re-exported so the stable path `cerastream_ipc::events::{MeterOwner, …}` still
// resolves after the audio-level wire types moved to `crate::audio_level`.
pub use crate::audio_level::{
    AudioInputLevel, AudioInputMeterState, MeterInputState, MeterOwner, MeterSourceIdentity,
    MeterUnavailableReason, AUDIO_LEVEL_FLOOR_DB,
};

/// A `device` hotplug change direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceChange {
    Added,
    Removed,
}

/// Terminal release evidence for an ordinary Stop that reported retirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSettlement {
    pub attempt_id: StartAttemptId,
    pub outcome: StopOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    Released,
    Quarantined,
}

/// Why a stream ended (`lifecycle-authority`). The first recorded cause wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    Operator,
    Reconfigure,
    Client,
    Engine,
}

/// The end of one engine stream identity. Lifecycle frames keep carrying it until
/// the engine creates the next identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamEnd {
    pub stream_id: StartAttemptId,
    pub outcome: StopOutcome,
    pub cause: StopCause,
    /// Time from the stream's commit to its end; zero for a stream that never committed.
    pub live_ms: u64,
}

/// The engine's own lifecycle facts, stamped on every lifecycle frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityView {
    pub stream_id: Option<StartAttemptId>,
    pub vacant: bool,
    pub capture_transition_active: bool,
    pub stop_cause: Option<StopCause>,
    pub last_end: Option<StreamEnd>,
}

impl Default for AuthorityView {
    fn default() -> Self {
        Self {
            stream_id: None,
            vacant: true,
            capture_transition_active: false,
            stop_cause: None,
            last_end: None,
        }
    }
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
        /// Present only on private subscribe-time lifecycle snapshots.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        snapshot: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<StartAttemptId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_settlement: Option<StopSettlement>,
        /// Additive (`lifecycle-authority`): the engine identity the frame describes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_id: Option<StartAttemptId>,
        /// Additive (`lifecycle-authority`): nothing owns the program or a Start fence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vacant: Option<bool>,
        /// Additive: a capture recovery is active for this authority stream.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_transition_active: Option<bool>,
        /// Additive (`lifecycle-authority`): the cause recorded for the current stream.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_cause: Option<StopCause>,
        /// Additive (`lifecycle-authority`): the latest stream end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_end: Option<StreamEnd>,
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
        ///
        /// Boxed for `clippy::large_enum_variant`; `Option<Box<_>>` serializes
        /// byte-identically to `Option<_>`, so this is not a wire change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_encode: Option<Box<ActiveEncode>>,
        /// Additive: what this session's PREVIEW branch is actually encoding
        /// with — a separate realized fact from [`ActiveEncode`], which describes
        /// the egress encode. Absent when the session has no preview branch, on a
        /// bare state-only heartbeat, and on a legacy emitter; absent is
        /// "unknown", never "software" and never "no capability" (the platform
        /// capability lives on `get-capabilities`, which a consumer can read
        /// while idle).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_encoder_realized: Option<PreviewEncoderRealized>,
        /// Additive (0.27.0): the running session's audio launch.
        #[serde(flatten)]
        session_audio: crate::messages::SessionAudio,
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
        /// Additive capture-probe cause. The Tier-2 `code` intentionally remains
        /// `capture_video_error` so older consumers with a closed code enum keep
        /// the event and ignore only this unknown field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_cause: Option<CaptureCause>,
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
        /// Additive (0.23.0): per-input channel levels; omitted for select-one audio.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<AudioInputLevel>,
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
        /// Additive (0.27.0): every idle meter target's state, with or without a
        /// reading; `inputs` keeps listing only targets with a reading.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        input_states: Vec<AudioInputMeterState>,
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
    pub(crate) fn lifecycle_key(&self) -> Option<(StreamState, Option<&StartAttemptId>)> {
        match self {
            Self::Status {
                state, attempt_id, ..
            } => Some((*state, attempt_id.as_ref())),
            _ => None,
        }
    }

    /// Mark a status as a read-only subscription receipt.
    #[must_use]
    pub fn as_snapshot(mut self) -> Self {
        if let Self::Status { snapshot, .. } = &mut self {
            *snapshot = true;
        }
        self
    }
    /// A plain `Status` heartbeat: no egress-spool telemetry. `seq` is filled by
    /// the bus at publish time.
    #[must_use]
    pub fn status(state: StreamState, streaming: bool, active_input: Option<String>) -> Self {
        Self::Status {
            seq: 0,
            state,
            streaming,
            snapshot: false,
            attempt_id: None,
            stop_settlement: None,
            stream_id: None,
            vacant: None,
            capture_transition_active: None,
            stop_cause: None,
            last_end: None,
            active_input,
            active_profile: None,
            buffering: None,
            spooled_bytes: None,
            data_headroom_bytes: None,
            disk_warning: None,
            active_encode: None,
            preview_encoder_realized: None,
            session_audio: crate::messages::SessionAudio::default(),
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
            snapshot: false,
            attempt_id: None,
            stop_settlement: None,
            stream_id: None,
            vacant: None,
            capture_transition_active: None,
            stop_cause: None,
            last_end: None,
            active_input,
            active_profile,
            buffering: None,
            spooled_bytes: None,
            data_headroom_bytes: None,
            disk_warning: None,
            active_encode: None,
            preview_encoder_realized: None,
            session_audio: crate::messages::SessionAudio::default(),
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
            snapshot: false,
            attempt_id: None,
            stop_settlement: None,
            stream_id: None,
            vacant: None,
            capture_transition_active: None,
            stop_cause: None,
            last_end: None,
            active_input: None,
            active_profile: None,
            buffering: Some(buffering),
            spooled_bytes: Some(spooled_bytes),
            data_headroom_bytes: Some(data_headroom_bytes),
            disk_warning: Some(disk_warning),
            active_encode: None,
            preview_encoder_realized: None,
            session_audio: crate::messages::SessionAudio::default(),
        }
    }

    /// Attach caller correlation sampled with the graph that produced the status.
    #[must_use]
    pub fn with_attempt(mut self, id: Option<StartAttemptId>) -> Self {
        if let Self::Status {
            attempt_id, state, ..
        } = &mut self
        {
            if *state != StreamState::Idle {
                *attempt_id = id;
            }
        }
        self
    }

    /// Stamp the engine's lifecycle facts (`lifecycle-authority`).
    #[must_use]
    pub fn with_authority(mut self, view: &AuthorityView) -> Self {
        if let Self::Status {
            stream_id,
            vacant,
            capture_transition_active,
            stop_cause,
            last_end,
            ..
        } = &mut self
        {
            stream_id.clone_from(&view.stream_id);
            *vacant = Some(view.vacant);
            *capture_transition_active = Some(view.capture_transition_active);
            *stop_cause = view.stop_cause;
            last_end.clone_from(&view.last_end);
        }
        self
    }

    /// Set or clear the resolved encode carried by a status event.
    #[must_use]
    pub fn with_active_encode(mut self, encode: Option<ActiveEncode>) -> Self {
        if let Self::Status { active_encode, .. } = &mut self {
            *active_encode = encode.map(Box::new);
        }
        self
    }

    #[must_use]
    pub fn with_stop_settlement(mut self, settlement: Option<StopSettlement>) -> Self {
        if let Self::Status {
            stop_settlement, ..
        } = &mut self
        {
            *stop_settlement = settlement;
        }
        self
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
    #[serde(skip)]
    pub(crate) audience: crate::bus::EventAudience,
    /// An engine lifecycle fact (a lifecycle publish, authority frame or snapshot),
    /// as opposed to a heartbeat. Only these reach an authority subscriber.
    #[serde(skip)]
    pub(crate) lifecycle: bool,
    /// A lifecycle fact's place in the authority view's own order, so an
    /// authority-only frame never takes a status `seq` another view would see.
    #[serde(skip)]
    pub(crate) authority_seq: u64,
    /// Kept out of the shared payload so ordinary subscribers never receive it.
    #[serde(skip)]
    pub(crate) authority_capture_transition_active: bool,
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
            audience: crate::bus::EventAudience::Everyone,
            lifecycle: false,
            authority_seq: 0,
            authority_capture_transition_active: false,
        }
    }

    pub(crate) fn take_authority_capture_transition(&mut self) {
        if let Event::Status {
            capture_transition_active,
            ..
        } = &mut self.params
        {
            self.authority_capture_transition_active =
                capture_transition_active.take().unwrap_or_default();
        }
    }

    pub(crate) fn stamp_authority_capture_transition(&mut self) {
        if let Event::Status {
            capture_transition_active,
            ..
        } = &mut self.params
        {
            *capture_transition_active = Some(self.authority_capture_transition_active);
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
            *active_encode = Some(Box::new(ActiveEncode {
                picture_shape: None,
                tier: None,
                codec: "h265".into(),
                resolution: "1920x1080".into(),
                framerate: 29.97,
                active_input: Some("video0".into()),
                switch_targets: None,
                decoder: Some("mppvideodec".into()),
                input_codec: Some("h264".into()),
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
            }));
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
    fn status_preview_encoder_realized_is_additive_and_back_compat() {
        let plain = Event::status(StreamState::Streaming, true, Some("video0".into()));
        let v = serde_json::to_value(&plain).unwrap();
        assert!(
            v.get("preview_encoder_realized").is_none(),
            "a session with no preview branch reports nothing, not software"
        );

        let legacy = json!({ "type": "status", "seq": 1, "state": "streaming", "streaming": true });
        let decoded: Event = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            Event::Status {
                preview_encoder_realized: None,
                ..
            }
        ));

        let mut ev = Event::status(StreamState::Streaming, true, Some("video0".into()));
        if let Event::Status {
            ref mut preview_encoder_realized,
            ..
        } = ev
        {
            *preview_encoder_realized = Some(PreviewEncoderRealized {
                selected_element: Some("hwpreviewenc".into()),
                realized_element: "x264enc".into(),
                mode: crate::messages::PreviewEncodeMode::Software,
                fallback_reason: Some(crate::messages::PreviewEncodeFallback::PropertyFailure {
                    property: "rc-mode".into(),
                }),
            });
        }
        ev.set_seq(5);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            v["preview_encoder_realized"]["selected_element"],
            "hwpreviewenc"
        );
        assert_eq!(v["preview_encoder_realized"]["realized_element"], "x264enc");
        assert_eq!(v["preview_encoder_realized"]["mode"], "software");
        assert_eq!(
            v["preview_encoder_realized"]["fallback_reason"]["code"],
            "property-failure"
        );
        assert_eq!(
            v["preview_encoder_realized"]["fallback_reason"]["property"],
            "rc-mode"
        );
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev, "preview_encoder_realized round-trips");
    }

    /// The preview branch and the egress encode are INDEPENDENTLY absent — a
    /// status can carry either, both, or neither, and neither implies the other.
    #[test]
    fn the_preview_and_egress_encode_reports_are_independent() {
        let mut ev = Event::status(StreamState::Streaming, true, None);
        if let Event::Status {
            ref mut preview_encoder_realized,
            ..
        } = ev
        {
            *preview_encoder_realized = Some(PreviewEncoderRealized {
                selected_element: None,
                realized_element: "x264enc".into(),
                mode: crate::messages::PreviewEncodeMode::Software,
                fallback_reason: None,
            });
        }
        let v = serde_json::to_value(&ev).unwrap();
        assert!(v.get("active_encode").is_none());
        assert!(v.get("preview_encoder_realized").is_some());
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
            capture_cause: None,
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
            capture_cause: None,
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
                device_address: None,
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
