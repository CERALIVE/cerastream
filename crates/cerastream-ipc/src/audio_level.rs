//! Wire types + constructors for the always-on `audio-level` event (ADR-0007 §8,
//! Todo 21). Kept in their own module (re-exported from [`crate::events`] so the
//! stable path `cerastream_ipc::events::{MeterOwner, …}` is unchanged) — the
//! `audio-level` variant itself lives on the [`crate::events::Event`] enum.

use serde::{Deserialize, Serialize};

use crate::events::Event;

/// The floor sentinel a non-finite (digital-silence) dBFS value serializes as,
/// since JSON has no `-Infinity`. Mirrors `preview::levels` `to_json`; a consumer
/// maps it back to "floor".
pub const AUDIO_LEVEL_FLOOR_DB: f64 = -1.0e6;

/// Per-input channel levels in dBFS; `embedded` names network-source audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioInputLevel {
    pub input_id: String,
    pub channels: u8,
    pub rms_db: Vec<f64>,
    pub peak_db: Vec<f64>,
}

/// Which owner produced an always-on audio-level sample (ADR-0007 §8). The idle
/// sidecar owns the device while idle (`IdleMeter`); the streaming audio leg owns
/// it while a session runs (`Active`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MeterOwner {
    Sidecar,
    Streaming,
}

/// Why an always-on audio-level event carries no real level (ADR-0007 §8). Every
/// handoff gap and every degenerate `audio.mode` maps to one of these — the meter
/// emits `unavailable`, never a fabricated silence level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterUnavailableReason {
    /// The device could not be released for a stream start within the bound.
    DeviceBusy,
    /// The selected audio device is absent (removed / not yet returned).
    NoDevice,
    /// `audio.mode` is `none`/silence — there is never a real level to report.
    ModeNone,
    /// A transient lease handoff is in flight (no confirmed owner right now).
    Handoff,
}

/// What one idle meter target reports (additive, 0.27.0). `no_signal` lives only
/// here: [`MeterUnavailableReason`] is frozen because older readers reject new reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterInputState {
    Level,
    Quiet,
    Muted,
    NoSignal,
    Absent,
    Busy,
    Unsupported,
    Stale,
}

/// One meter target's state, keyed by the `input_id` it was set with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioInputMeterState {
    pub input_id: String,
    pub state: MeterInputState,
}

/// The `source` of an always-on audio-level sample (ADR-0007 §8): the reboot-stable
/// hardware identity (Todo 20's `stable_id`) plus which owner is sampling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeterSourceIdentity {
    /// The device's reboot-stable identity (`stable_id`), when known. Absent when
    /// the selected device exposes no persistent attribute to key on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Which owner produced this sample.
    pub owner: MeterOwner,
}

impl Event {
    /// An always-on `audio-level` event carrying a real per-channel level from
    /// `owner` (ADR-0007). Non-finite (digital-silence) dBFS values serialize as
    /// the [`AUDIO_LEVEL_FLOOR_DB`] sentinel, since JSON has no `-Infinity`; the
    /// reported `floor_db` tells the consumer which value means "floor". `seq` is
    /// filled by the bus at publish time.
    #[must_use]
    pub fn audio_level(
        owner: MeterOwner,
        identity: Option<String>,
        rms_db: &[f64],
        peak_db: &[f64],
    ) -> Self {
        let floor = |v: &f64| {
            if v.is_finite() {
                *v
            } else {
                AUDIO_LEVEL_FLOOR_DB
            }
        };
        let channels = u8::try_from(rms_db.len().max(peak_db.len())).unwrap_or(u8::MAX);
        Self::AudioLevel {
            inputs: vec![],
            seq: 0,
            source: Some(MeterSourceIdentity { identity, owner }),
            channels: Some(channels),
            rms_db: Some(rms_db.iter().map(floor).collect()),
            peak_db: Some(peak_db.iter().map(floor).collect()),
            floor_db: Some(AUDIO_LEVEL_FLOOR_DB),
            unavailable: None,
            reason: None,
            input_states: vec![],
        }
    }

    /// An always-on `audio-level` `unavailable` event — never a fabricated level
    /// (ADR-0007). `seq` is filled by the bus at publish time.
    #[must_use]
    pub fn audio_level_unavailable(reason: MeterUnavailableReason) -> Self {
        Self::AudioLevel {
            inputs: vec![],
            seq: 0,
            source: None,
            channels: None,
            rms_db: None,
            peak_db: None,
            floor_db: None,
            unavailable: Some(true),
            reason: Some(reason),
            input_states: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::events::Event;
    use crate::messages::EventTopic;

    use super::*;

    #[test]
    fn audio_level_event_serializes_a_real_level() {
        let mut ev = Event::audio_level(
            MeterOwner::Sidecar,
            Some("usb:19f7:0003:SN-A".into()),
            &[-12.0, -18.0],
            &[-6.0, -9.0],
        );
        ev.set_seq(3);
        assert_eq!(ev.topic(), EventTopic::AudioLevel);
        assert_eq!(ev.seq(), 3);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "audio-level");
        assert_eq!(v["seq"], 3);
        assert_eq!(v["source"]["owner"], "sidecar");
        assert_eq!(v["source"]["identity"], "usb:19f7:0003:SN-A");
        assert_eq!(v["channels"], 2);
        assert_eq!(v["rms_db"][0], -12.0);
        assert_eq!(v["peak_db"][1], -9.0);
        assert_eq!(v["floor_db"], -1.0e6);
        // A level event never carries the unavailable discriminant.
        assert!(v.get("unavailable").is_none());
        assert!(v.get("reason").is_none());
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn audio_level_silence_serializes_as_floor_sentinel() {
        let ev = Event::audio_level(MeterOwner::Streaming, None, &[f64::NEG_INFINITY], &[-3.0]);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["source"]["owner"], "streaming");
        // No identity when the device has no stable id.
        assert!(v["source"].get("identity").is_none());
        assert_eq!(v["rms_db"][0], -1.0e6, "digital silence maps to the floor");
        assert_eq!(v["peak_db"][0], -3.0);
    }

    #[test]
    fn audio_level_unavailable_never_carries_a_level() {
        for (reason, wire) in [
            (MeterUnavailableReason::DeviceBusy, "device_busy"),
            (MeterUnavailableReason::NoDevice, "no_device"),
            (MeterUnavailableReason::ModeNone, "mode_none"),
            (MeterUnavailableReason::Handoff, "handoff"),
        ] {
            let mut ev = Event::audio_level_unavailable(reason);
            ev.set_seq(9);
            let v = serde_json::to_value(&ev).unwrap();
            assert_eq!(v["type"], "audio-level");
            assert_eq!(v["unavailable"], true);
            assert_eq!(v["reason"], wire);
            // An unavailable event fabricates no level fields.
            for absent in ["source", "channels", "rms_db", "peak_db", "floor_db"] {
                assert!(v.get(absent).is_none(), "unavailable must omit {absent}");
            }
            let back: Event = serde_json::from_value(v).unwrap();
            assert_eq!(back, ev);
        }
    }

    #[test]
    fn audio_level_topic_is_the_eighth_additive_topic() {
        // Pin the whole prefix rather than just the length: an additive topic
        // APPENDS, so every earlier index must survive unchanged, and asserting
        // that directly keeps holding as later topics are added.
        assert_eq!(
            EventTopic::ALL[..8],
            [
                EventTopic::Status,
                EventTopic::Switch,
                EventTopic::Device,
                EventTopic::Bitrate,
                EventTopic::SrtStats,
                EventTopic::Error,
                EventTopic::Preview,
                EventTopic::AudioLevel,
            ]
        );
        assert_eq!(
            serde_json::to_value(EventTopic::AudioLevel).unwrap(),
            "audio-level"
        );
    }
}
