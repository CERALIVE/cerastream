//! `change-config` wire types — the transactional live config change (Todo 9).
//!
//! Additive to the v1 protocol: a `change-config` request carries a **delta** of
//! [`crate::messages::StartParams`], not a whole config, so a caller can retune
//! one field without re-sending (and possibly re-deriving) the rest. The engine
//! merges the delta onto the params of the live session and runs the whole
//! stop → rebuild → connect → play → outcome-gate → commit sequence under the
//! SAME lifecycle mutex `start`/`stop` hold. A composition-only delta on a running
//! composition edits the live graph instead, and a camera swap there releases
//! that mutex once its splice is staged.
//!
//! The transaction reports through the additive `config-change` event
//! ([`crate::events::Event::ConfigChange`]), one per [`ConfigChangePhase`]; the
//! RPC result echoes the terminal phase and the `attempt_id` that correlates the
//! two. [`crate::messages::StreamState`] is deliberately UNCHANGED — a config
//! change is not a new stream state, it is a transaction over the existing one.
//!
//! These types live in their own module (rather than `messages.rs`) purely to
//! respect the pure-LOC ceiling registered for `messages.rs`; they are re-exported
//! from `crate::messages` so the stable path callers already use still resolves.

use serde::{Deserialize, Serialize};

use crate::events::FailoverRatePolicy;
use crate::messages::{CaptureDeviceKind, CompositionConfig, StreamState, VideoCodec};

/// Phase of one `change-config` transaction (`configChangePhaseSchema`).
///
/// `Applying` is published once, at entry. Exactly ONE terminal phase follows:
/// `Applied` (the new config satisfied the outcome gate), `Reverted` (it did not,
/// and the single known-good rollback attempt DID), or `RollbackFailed`
/// (neither outcome was confirmed; consult the state and reason).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigChangePhase {
    /// The transaction has begun; the live session is being replaced.
    Applying,
    /// The new config reached PLAYING and satisfied the outcome gate.
    Applied,
    /// The new config failed; the known-good config was restored and IT
    /// satisfied the outcome gate. The stream is live on the previous config.
    Reverted,
    /// No confirmed installation or restoration. `picture_unconfirmed_live`
    /// keeps a viable program streaming without accepting the new settings.
    /// A failed recovery without a viable stream ends in Idle.
    RollbackFailed,
}

impl ConfigChangePhase {
    /// The stable wire token (matches the serde rename / TS enum value).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Reverted => "reverted",
            Self::RollbackFailed => "rollback_failed",
        }
    }

    /// Whether this phase ends the transaction (no further event will follow for
    /// the same `attempt_id`).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Applying)
    }

    /// The four phases, in transaction order (count-assertion source).
    pub const ALL: [Self; 4] = [
        Self::Applying,
        Self::Applied,
        Self::Reverted,
        Self::RollbackFailed,
    ];
}

/// Distinct `reason` token for a teardown-deadline overrun, published with
/// [`ConfigChangePhase::RollbackFailed`].
///
/// This is a TERMINAL supervisor escalation, not an ordinary failure: the engine
/// could not prove the old session released its devices within the bound, so it
/// refuses to build a second session (which would race the first for the same
/// capture hardware) and goes Idle instead. Consumers render it distinctly from a
/// plain rollback failure.
pub const REASON_TEARDOWN_TIMEOUT: &str = "teardown_timeout";

/// `change-config` params (`changeConfigParamsSchema`) — a delta of
/// [`crate::messages::StartParams`].
///
/// Every field is optional and absent ⇒ "keep the live value". At least one must
/// be present; an empty delta is a typed `cerastream.params.invalid`. The merged
/// result is validated BEFORE the live session is touched (prevention first), so
/// an unrealizable request fails synchronously with the stream still running and
/// NO `config-change` event published at all.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChangeConfigParams {
    /// The authority stream this delta is for, not a setting to change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<crate::start_attempt::StartAttemptId>,
    /// Caller correlation, echoed in every result and event for this delta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<ChangeAttemptId>,
    /// Additive (`change-receipt`): keep this change's terminal for
    /// `get-change-receipt` under `(hello.instance_id, stream_id, attempt_id)`.
    /// Requires both ids; not a setting. Absent keeps nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub receipt: bool,
    /// New pipeline id / profile name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// New capture/encode resolution as `"WxH"` pixels (e.g. `"3840x2160"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// New capture/encode framerate in fps (e.g. `29.97`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<f64>,
    /// New egress video codec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<VideoCodec>,
    /// New active input device id. A source change rides this same transaction —
    /// it is NOT the live `switch-input` path (which cannot change caps).
    /// Absent retains the selection; null clears it (e.g. for test/network sources).
    /// Null requires the emitted `CAPTURE_SELECTION_CLEAR_FEATURE`.
    #[serde(
        default,
        deserialize_with = "nullable_delta",
        skip_serializing_if = "Option::is_none"
    )]
    pub input_id: Option<Option<String>>,
    /// New capture MODE family of the active device (0.11.0), naming a
    /// `list-devices.device.modes[].pipeline_kind`.
    ///
    /// Switching a LIVE device between a libuvc-driven family (`uvc_h264` /
    /// `uvc_h265`) and the v4l2-driven `mjpeg` cannot be a plain rebuild: libuvc
    /// detaches `uvcvideo` for the whole leg, so the `/dev/videoN` node the MJPEG
    /// leg needs DOES NOT EXIST until the hold is released — and once released the
    /// node returns asynchronously, possibly under a different number. The engine
    /// therefore runs a release → re-enumeration-barrier → open transaction and
    /// rolls back honestly if the barrier times out.
    ///
    /// Absent retains the live override; null clears it so the destination uses
    /// the existing pipeline/caps/output-codec defaults, without pinning a family.
    /// Null requires the emitted `CAPTURE_SELECTION_CLEAR_FEATURE`.
    #[serde(
        default,
        deserialize_with = "nullable_delta",
        skip_serializing_if = "Option::is_none"
    )]
    pub input_mode: Option<Option<CaptureDeviceKind>>,
    /// Absent keeps composition; explicit null disables it by rebuilding the session.
    /// An object replaces the live composition settings.
    /// When it is the only delta on an already-composed session, layout/alpha are
    /// property writes and a changed secondary id uses live capture rebind.
    #[serde(
        default,
        deserialize_with = "nullable_delta",
        skip_serializing_if = "Option::is_none"
    )]
    pub composition: Option<Option<CompositionConfig>>,
    /// Absent keeps the live failover policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_rate_policy: Option<FailoverRatePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_shape: Option<crate::messages::PictureShape>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChangeAttemptId(String);

impl TryFrom<String> for ChangeAttemptId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !(1..=64).contains(&value.len())
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(
                "change attempt_id must contain 1–64 ASCII letters, digits, hyphens or underscores",
            );
        }
        Ok(Self(value))
    }
}

impl From<ChangeAttemptId> for String {
    fn from(id: ChangeAttemptId) -> Self {
        id.0
    }
}

impl ChangeAttemptId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn nullable_delta<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

impl ChangeConfigParams {
    /// Whether the delta carries no field at all (a no-op request).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pipeline.is_none()
            && self.resolution.is_none()
            && self.framerate.is_none()
            && self.codec.is_none()
            && self.input_id.is_none()
            && self.input_mode.is_none()
            && self.composition.is_none()
            && self.failover_rate_policy.is_none()
            && self.picture_shape.is_none()
    }

    /// Whether this delta can use composition's live property/rebind path rather
    /// than replacing the whole session.
    #[must_use]
    pub const fn is_composition_only(&self) -> bool {
        matches!(self.composition, Some(Some(_)))
            && self.pipeline.is_none()
            && self.resolution.is_none()
            && self.framerate.is_none()
            && self.codec.is_none()
            && self.input_id.is_none()
            && self.input_mode.is_none()
            && self.failover_rate_policy.is_none()
            && self.picture_shape.is_none()
    }

    /// Whether the delta asks for another resolution and nothing else. The running
    /// encoder can make that one without a new session, if it supports it.
    #[must_use]
    pub const fn is_resolution_only(&self) -> bool {
        self.resolution.is_some()
            && self.pipeline.is_none()
            && self.framerate.is_none()
            && self.codec.is_none()
            && self.input_id.is_none()
            && self.input_mode.is_none()
            && self.composition.is_none()
            && self.failover_rate_policy.is_none()
            && self.picture_shape.is_none()
    }
}

/// `change-config` result (`changeConfigResultSchema`).
///
/// Returned `Ok` for every phase the transaction actually reached — including
/// [`ConfigChangePhase::RollbackFailed`], which is an honest outcome rather than
/// an RPC error. A Tier-1 error is returned ONLY when the transaction never
/// started (not streaming, busy, or invalid params), so a caller can tell
/// "nothing happened" from "something happened and here is what".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeConfigResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_size: Option<String>,
    /// Correlates this result with every `config-change` event of the attempt.
    pub attempt_id: String,
    /// The terminal phase the transaction reached.
    pub phase: ConfigChangePhase,
    /// Engine stream state at the reply: `streaming` after applied/reverted,
    /// `streaming` for `rollback_failed` with `picture_unconfirmed_live`,
    /// `idle` on loss of the stream, or `stopping` or `idle` after Stop.
    pub state: StreamState,
    /// Machine-stable failure reason for a non-`applied` phase; absent on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `error.data.reason` beside `cerastream.state.change_receipt_capacity`: the receipt
/// table is full, so a receipt-keeping change was refused before it started.
pub const CHANGE_RECEIPT_CAPACITY: &str = "change-receipt-capacity";
/// `cerastream.params.invalid` prefix: `receipt` without `stream_id` and `attempt_id`.
pub const CHANGE_RECEIPT_KEY_REQUIRED: &str = "change-receipt-key-required";
/// `cerastream.params.invalid` prefix: a receipt is already kept under this key,
/// so the request did not run; read it with `get-change-receipt`.
pub const CHANGE_RECEIPT_DUPLICATE: &str = "change-receipt-duplicate";

/// The exact key of one receipt-keeping change (`changeReceiptKeySchema`): the
/// engine process (`hello.instance_id`), the stream the change named, and the
/// change's own attempt id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeReceiptKey {
    pub instance_id: uuid::Uuid,
    pub stream_id: crate::start_attempt::StartAttemptId,
    pub attempt_id: ChangeAttemptId,
}

/// `get-change-receipt` result (`changeReceiptSchema`). Only `Settled` is a
/// verdict: every other status leaves the change's outcome unknown, never
/// evidence that it was not installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChangeReceipt {
    /// The change's one immutable terminal, as its reply and terminal event
    /// carry it; never `applying`.
    Settled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locked_size: Option<String>,
        phase: ConfigChangePhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Admitted, and not yet decided.
    Pending,
    /// No receipt under this key: never kept, refused before `applying` with no
    /// verdict, or already acknowledged.
    NotFound,
    /// The key names another engine process.
    InstanceMismatch,
}

/// `ack-change-receipt` result (`ackChangeReceiptResultSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckChangeReceiptResult {
    /// This call retired a settled receipt; `false` when it retired none.
    pub retired: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_tokens_are_snake_case_and_match_as_str() {
        for phase in ConfigChangePhase::ALL {
            let wire = serde_json::to_string(&phase).unwrap();
            assert_eq!(wire, format!("\"{}\"", phase.as_str()));
        }
        assert_eq!(
            serde_json::to_string(&ConfigChangePhase::RollbackFailed).unwrap(),
            "\"rollback_failed\""
        );
    }

    #[test]
    fn only_applying_is_non_terminal() {
        assert!(!ConfigChangePhase::Applying.is_terminal());
        for phase in [
            ConfigChangePhase::Applied,
            ConfigChangePhase::Reverted,
            ConfigChangePhase::RollbackFailed,
        ] {
            assert!(phase.is_terminal(), "{phase:?} ends the transaction");
        }
    }

    #[test]
    fn failover_policy_alone_is_a_delta_but_not_a_composition_property_change() {
        let delta = ChangeConfigParams {
            failover_rate_policy: Some(FailoverRatePolicy::Adapt),
            ..Default::default()
        };
        assert!(!delta.is_empty());
        assert!(!delta.is_composition_only());
        assert_eq!(
            serde_json::to_value(delta).unwrap(),
            serde_json::json!({"failover_rate_policy": "adapt"})
        );
    }

    #[test]
    fn a_resolution_with_any_other_field_is_not_a_resolution_only_delta() {
        let parse = |delta| serde_json::from_value::<ChangeConfigParams>(delta).unwrap();
        let alone = serde_json::json!({"resolution": "1280x720", "attempt_id": "one"});
        assert!(parse(alone).is_resolution_only());
        assert!(!parse(serde_json::json!({"framerate": 30.0})).is_resolution_only());
        for (field, value) in [
            ("framerate", serde_json::json!(30.0)),
            ("codec", serde_json::json!("h264")),
            ("pipeline", serde_json::json!("auto")),
            ("input_id", serde_json::json!(null)),
            ("input_mode", serde_json::json!(null)),
            ("composition", serde_json::json!(null)),
            ("failover_rate_policy", serde_json::json!("adapt")),
            ("picture_shape", serde_json::json!("vertical")),
        ] {
            let mut delta = serde_json::json!({"resolution": "1280x720"});
            delta[field] = value;
            assert!(!parse(delta).is_resolution_only(), "{field}");
        }
    }

    #[test]
    fn empty_delta_is_detected_and_absent_fields_do_not_serialize() {
        let empty = ChangeConfigParams::default();
        assert!(empty.is_empty());
        let v = serde_json::to_value(&empty).unwrap();
        assert_eq!(
            v,
            serde_json::json!({}),
            "an empty delta is an empty object"
        );

        let one = ChangeConfigParams {
            resolution: Some("3840x2160".into()),
            ..Default::default()
        };
        assert!(!one.is_empty());
        let v = serde_json::to_value(&one).unwrap();
        assert_eq!(v["resolution"], "3840x2160");
        assert!(v.get("framerate").is_none());
        assert!(v.get("input_id").is_none());
    }

    #[test]
    fn delta_carries_input_id_so_a_source_change_rides_the_transaction() {
        let delta = ChangeConfigParams {
            input_id: Some(Some("video1".into())),
            ..Default::default()
        };
        let wire = serde_json::to_string(&delta).unwrap();
        assert_eq!(wire, r#"{"input_id":"video1"}"#);
        let back: ChangeConfigParams = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, delta);
    }

    #[test]
    fn selector_nulls_round_trip_as_nonempty_rebuild_deltas() {
        for wire in [r#"{"input_mode":null}"#, r#"{"input_id":null}"#] {
            let delta: ChangeConfigParams = serde_json::from_str(wire).unwrap();
            assert!(!delta.is_empty(), "{wire} must not disappear as omission");
            assert!(!delta.is_composition_only());
            assert_eq!(serde_json::to_string(&delta).unwrap(), wire);
        }
    }

    #[test]
    fn delta_carries_a_complete_composition_request() {
        let delta: ChangeConfigParams = serde_json::from_value(serde_json::json!({
            "composition": {
                "secondary_input_id": "video1",
                "layout": "pip-bottom-left",
                "alpha": 0.75
            }
        }))
        .unwrap();
        assert!(!delta.is_empty());
        let composition = delta.composition.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(composition.secondary_input_id, "video1");
        assert_eq!(composition.layout.as_str(), "pip-bottom-left");
        assert_eq!(composition.alpha, Some(0.75));
    }

    #[test]
    fn explicit_composition_null_is_a_clear_delta_not_an_omitted_field() {
        let clear: ChangeConfigParams = serde_json::from_str(r#"{"composition":null}"#).unwrap();
        assert!(!clear.is_empty());
        assert!(
            !clear.is_composition_only(),
            "disable must rebuild the switching graph"
        );
        assert_eq!(
            serde_json::to_value(clear).unwrap(),
            serde_json::json!({"composition": null})
        );
        let omitted: ChangeConfigParams = serde_json::from_str("{}").unwrap();
        assert!(omitted.is_empty());
        assert_eq!(
            serde_json::to_value(omitted).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn a_receipt_is_an_opt_in_and_never_a_setting() {
        let legacy: ChangeConfigParams =
            serde_json::from_str(r#"{"resolution":"1280x720"}"#).unwrap();
        assert!(!legacy.receipt);
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"resolution":"1280x720"}"#,
            "a legacy delta is unchanged on the wire"
        );
        let alone: ChangeConfigParams = serde_json::from_str(r#"{"receipt":true}"#).unwrap();
        assert!(alone.receipt && alone.is_empty());
    }

    #[test]
    fn a_receipt_key_is_exact_and_its_result_is_tagged_by_status() {
        let key = serde_json::json!({
            "instance_id": "3f2a6c1e-8d4b-4e9a-9c1f-0b7d5e6a2c48",
            "stream_id": "6a1b2c3d-4e5f-4a7b-8c9d-0e1f2a3b4c5d",
            "attempt_id": "apply-1"
        });
        let parsed: ChangeReceiptKey = serde_json::from_value(key.clone()).unwrap();
        assert_eq!(parsed.attempt_id.as_str(), "apply-1");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), key);
        let mut extra = key.clone();
        extra["receipt"] = serde_json::json!(true);
        assert!(serde_json::from_value::<ChangeReceiptKey>(extra).is_err());
        let mut missing = key;
        missing.as_object_mut().unwrap().remove("stream_id");
        assert!(serde_json::from_value::<ChangeReceiptKey>(missing).is_err());
        for (receipt, wire) in [
            (
                ChangeReceipt::Settled {
                    locked_size: None,
                    phase: ConfigChangePhase::Applied,
                    reason: None,
                },
                serde_json::json!({"status": "settled", "phase": "applied"}),
            ),
            (
                ChangeReceipt::Settled {
                    locked_size: None,
                    phase: ConfigChangePhase::RollbackFailed,
                    reason: Some("stopped".into()),
                },
                serde_json::json!({"status": "settled", "phase": "rollback_failed", "reason": "stopped"}),
            ),
            (
                ChangeReceipt::Pending,
                serde_json::json!({"status": "pending"}),
            ),
            (
                ChangeReceipt::NotFound,
                serde_json::json!({"status": "not_found"}),
            ),
            (
                ChangeReceipt::InstanceMismatch,
                serde_json::json!({"status": "instance_mismatch"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&receipt).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<ChangeReceipt>(wire).unwrap(),
                receipt
            );
        }
    }

    #[test]
    fn result_round_trips_and_omits_absent_reason() {
        let ok = ChangeConfigResult {
            locked_size: None,
            attempt_id: "cc-1".into(),
            phase: ConfigChangePhase::Applied,
            state: StreamState::Streaming,
            reason: None,
        };
        let v = serde_json::to_value(&ok).unwrap();
        assert_eq!(v["attempt_id"], "cc-1");
        assert_eq!(v["phase"], "applied");
        assert_eq!(v["state"], "streaming");
        assert!(v.get("reason").is_none());
        let back: ChangeConfigResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, ok);

        let failed = ChangeConfigResult {
            locked_size: None,
            attempt_id: "cc-2".into(),
            phase: ConfigChangePhase::RollbackFailed,
            state: StreamState::Idle,
            reason: Some(REASON_TEARDOWN_TIMEOUT.into()),
        };
        let v = serde_json::to_value(&failed).unwrap();
        assert_eq!(v["phase"], "rollback_failed");
        assert_eq!(v["state"], "idle");
        assert_eq!(v["reason"], "teardown_timeout");
    }
}
