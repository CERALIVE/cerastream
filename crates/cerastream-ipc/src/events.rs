//! Server → client `event` notification payloads (schema.md "Events").
//!
//! Each event is the inner `params` of an `rpcEventSchema`: `{ type, seq, … }`.
//! `type` discriminates; `seq` is a per-type monotonic counter assigned by the
//! [`crate::EventBus`]. These mirror the discriminated union in
//! `bindings/typescript/src/events.ts`.

use serde::{Deserialize, Serialize};

use crate::error::{ProcessErrorCode, ProcessErrorSource};
use crate::messages::{CaptureDevice, EventTopic, InputMode, MediaClass, StreamState};

/// A `device` hotplug change direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceChange {
    Added,
    Removed,
}

/// The inner `params` of an `event` notification — one variant per topic,
/// internally tagged by `type` (mirrors `eventParamsSchema`). The `seq` field is
/// assigned at publish time by the [`crate::EventBus`]; constructors below take
/// the topic-specific fields and the bus fills `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Event {
    /// Stream state change + heartbeat.
    Status {
        seq: u64,
        state: StreamState,
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_input: Option<String>,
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
    },
    /// Preview session lifecycle.
    Preview {
        seq: u64,
        session_id: String,
        phase: String,
    },
}

impl Event {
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
            | Self::Preview { seq, .. } => *seq,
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
            | Self::Preview { seq, .. } => *seq = value,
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
        let ev = Event::Status {
            seq: 1,
            state: StreamState::Streaming,
            streaming: true,
            active_input: Some("video0".into()),
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "status");
        assert_eq!(v["seq"], 1);
        assert_eq!(v["state"], "streaming");
        assert_eq!(v["streaming"], true);
        assert_eq!(v["active_input"], "video0");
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
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["code"], "srt_connect_failed");
        assert_eq!(v["source"], "engine");
        assert_eq!(v["reason"], "connection timed out");
    }

    #[test]
    fn full_envelope_round_trips() {
        let env = EventEnvelope::new(Event::Status {
            seq: 9,
            state: StreamState::Idle,
            streaming: false,
            active_input: None,
        });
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
