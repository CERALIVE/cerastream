//! `reload-config` params/result types (`schema.md` §"3. reload-config").
//!
//! Split out of [`super`] so the idle-safe reload surface lives in one place.
//! Every type is re-exported from `messages`, so no import path changed.

use serde::{Deserialize, Serialize};

use super::preview_encode::PreviewEncodeMode;
use super::AudioBackendWire;
use super::BalancerAlgorithm;
use super::BitrateControl;
use crate::events::FailoverRatePolicy;

/// Bitrate fields of `reload-config` (all optional — post-clamp partial update).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadBitrate {
    /// New lower bound (kbps); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bitrate: Option<u32>,
    /// New upper bound (kbps); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bitrate: Option<u32>,
    /// New balancer algorithm; unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancer: Option<BalancerAlgorithm>,
}

/// SRT fields of `reload-config` (all optional).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadSrt {
    /// New SRT receive latency (ms); unchanged when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
}

/// Optional audio fields of `reload-config`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadAudioConfig {
    /// Additive: persist the audio-capture backend for subsequent starts. While
    /// idle the monitor is reconfigured before the ack; while live the graph is
    /// untouched and the monitor follows at the next session boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<AudioBackendWire>,
    /// Legacy unsigned delay in milliseconds. Dispatch rejects values above
    /// [`crate::constants::AUDIO_DELAY_MAX_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
    /// Signed 32-bit milliseconds (negative means earlier). Without `live_only: true`
    /// this is only echoed; only [`Self::delay_ms`] can change the live delay.
    /// Check `lifecycle-authority`, target the current `stream_id` with `live_only: true`
    /// and require `live: "applied"` for this field to take precedence. The engine
    /// clamps the applied delay to `±AUDIO_DELAY_MAX_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms_signed: Option<i32>,
    /// Additive (0.9.0): the ALSA card the IDLE level meter should prefer. Nested
    /// `Option` keeps three wire states apart — absent leaves it unchanged, explicit
    /// `null` restores auto-pick, a string prefers that card. A PREFERENCE, never a
    /// pin (ADR-0007 §11). Full contract: `docs/adr/schema.md` 0.9.0.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub meter_device: Option<Option<String>>,
}

/// Deserialize a nested `Option<Option<T>>` so an ABSENT key stays distinguishable
/// from an explicit `null` — serde's stock `Option` impl collapses both to `None`.
pub(super) fn double_option<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

/// `reload-config` params (`reloadConfigParamsSchema`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReloadConfigParams {
    /// Bitrate fields to update; absent leaves them unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<ReloadBitrate>,
    /// SRT fields to update; absent leaves them unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srt: Option<ReloadSrt>,
    /// Additive (Phase 1.5): live audio A/V-sync delay. Absent on legacy callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<ReloadAudioConfig>,
    /// Additive: which encoder the LIVE preview branch should use. Absent leaves
    /// the engine's current selection unchanged.
    ///
    /// This rides `reload-config` — the idle-safe surface — and NOT
    /// `change-config`, because `change-config` transactionally replaces a LIVE
    /// stream and the preview encoder is fixed when a session graph is built.
    /// Setting it therefore takes effect on the NEXT stream session; it never
    /// swaps an encoder mid-stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_encode: Option<PreviewEncodeMode>,
    /// Absent leaves the selected failover policy unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_rate_policy: Option<FailoverRatePolicy>,
    /// Additive (`lifecycle-authority`): apply only to the live stream named by
    /// `stream_id`, all or nothing; never install an idle reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_only: Option<bool>,
    /// The stream a `live_only` reload is for. Required with `live_only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<crate::start_attempt::StartAttemptId>,
}

impl ReloadConfigParams {
    /// The stream a `live_only` reload is for. Dispatch refuses the flag without
    /// one, so the engine reads the target here instead of re-checking it.
    #[must_use]
    pub fn live_target(&self) -> Option<&crate::start_attempt::StartAttemptId> {
        self.stream_id
            .as_ref()
            .filter(|_| self.live_only == Some(true))
    }
}

/// `reload-config` result (`reloadConfigResultSchema`).
///
/// Additive (0.5.0): when the reload carries a bitrate change but a PASSTHROUGH
/// graph is active, the bitrate is NOT applied — `bitrate_control` = `source-fixed`
/// with `reason` = `"passthrough"` report that. Other settings are independent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadConfigResult {
    /// Unflagged replies can echo unapplied fields, notably
    /// [`ReloadAudioConfig::delay_ms_signed`]. Check [`Self::live`] for targeted reloads.
    pub applied: ReloadConfigParams,
    /// Additive (0.5.0): bitrate ownership when the reload carried a bitrate change;
    /// absent when no bitrate change was requested or on legacy emitters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_control: Option<BitrateControl>,
    /// Additive (0.5.0): machine-stable non-applied reason (`"passthrough"`) when a
    /// bitrate change could not be applied; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Additive application timing for graph-bound settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies: Option<ReloadApplies>,
    /// Additive (`lifecycle-authority`): the outcome of a `live_only` reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<ReloadLive>,
}

/// What a `live_only` reload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadLive {
    /// Every field was applied to the named live stream.
    Applied,
    /// The stream is not live but still owns its Start, rebuild or retained slot;
    /// only the audio backend preference was saved.
    NextOnly,
    /// Nothing was written.
    NotLive,
}

/// When a graph-bound reload becomes visible to a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReloadApplies {
    /// The current graph is untouched; the setting is used by the next session.
    NextSession,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A caller that predates the field must keep parsing, and must land on
    /// "unchanged" — never on an implied software downgrade.
    #[test]
    fn preview_encode_is_additive_and_back_compat() {
        let legacy: ReloadConfigParams =
            serde_json::from_value(json!({ "bitrate": { "max_bitrate": 6000 } })).unwrap();
        assert_eq!(legacy.preview_encode, None);

        let requested: ReloadConfigParams =
            serde_json::from_value(json!({ "preview_encode": "hardware" })).unwrap();
        assert_eq!(requested.preview_encode, Some(PreviewEncodeMode::Hardware));
    }

    /// An untouched reload stays byte-identical on the wire: the new key is
    /// skipped when absent, so a legacy consumer sees no new field.
    #[test]
    fn an_untouched_reload_serializes_without_the_new_key() {
        let params = ReloadConfigParams::default();
        assert_eq!(serde_json::to_value(params).unwrap(), json!({}));
    }

    #[test]
    fn backend_reload_and_next_session_ack_are_additive() {
        let params: ReloadConfigParams =
            serde_json::from_value(json!({ "audio": { "backend": "alsa" } })).unwrap();
        assert_eq!(
            params.audio.as_ref().and_then(|audio| audio.backend),
            Some(super::super::AudioBackendWire::Alsa)
        );

        let result = ReloadConfigResult {
            live: None,
            applied: params,
            bitrate_control: None,
            reason: None,
            applies: Some(ReloadApplies::NextSession),
        };
        assert_eq!(
            serde_json::to_value(result).unwrap()["applies"],
            "next-session"
        );
    }
}
