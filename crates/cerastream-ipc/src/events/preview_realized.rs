//! The realized PREVIEW encode reported on the `status` event as
//! `preview_encoder_realized`.
//!
//! Split out of [`super`] for the same reason [`super::active_encode`] is: the
//! status event now carries two independent realized-graph reports, and the
//! preview branch is not the egress encode. Re-exported from `events`.
//!
//! ## Why this is a SEPARATE fact from the capability
//!
//! Three preview-encoder facts exist, with three different lifetimes, and
//! collapsing any pair of them produces a lie an operator cannot debug:
//!
//! | Fact | Lifetime | Channel |
//! |------|----------|---------|
//! | does this platform publish a preview encoder at all | process | `get-capabilities` → `preview.preview_hw_capability` |
//! | which encoder the operator asked for | persisted | CeraUI's own config (never an engine-status fact) |
//! | which encoder this session's graph actually got | session | THIS type |
//!
//! The capability rides `get-capabilities` because a consumer fetches that while
//! IDLE; a capability that only appeared on live status would be invisible until
//! a stream ran, which is exactly when the operator is choosing the setting.

use serde::{Deserialize, Serialize};

use crate::messages::{PreviewEncodeFallback, PreviewEncodeMode};

/// What this session's preview branch is ACTUALLY encoding with
/// (`previewEncoderRealizedSchema`), reported on the `status` event as
/// `preview_encoder_realized`.
///
/// Present only while a session has a preview branch spliced into its graph —
/// the branch exists for the life of the session even while its valve is closed,
/// so this reports the built graph, not whether anyone is watching. ABSENT means
/// "no preview branch, or a legacy emitter", which is NOT the same statement as
/// `mode: software` (a branch exists and is encoding in software) and NOT the
/// same statement as `preview_hw_capability: false` (the platform publishes no
/// preview encoder at all). Never default one into another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewEncoderRealized {
    /// The encoder element this platform's HAL descriptor publishes for preview.
    /// Present whenever the platform publishes one — including when the operator
    /// chose software anyway, which is what makes "capable but not used"
    /// distinguishable from "nothing to use". Absent on a platform with no
    /// preview capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_element: Option<String>,
    /// The encoder element actually built into this session's preview branch —
    /// the portable software encoder, or the platform's own preview encoder when
    /// hardware was asked for and delivered. Differs from `selected_element`
    /// exactly when a hardware request fell back, and `fallback_reason` then says
    /// why.
    pub realized_element: String,
    /// Which encoder family the preview branch is realized with. This is the
    /// ACTIVE mode, never the requested one — the request is CeraUI's persisted
    /// config and is deliberately not an engine-status fact.
    pub mode: PreviewEncodeMode,
    /// Why a `hardware` request is encoding in software anyway. Absent is the
    /// normal case: the operator chose software, hardware was asked for and
    /// delivered, or the platform never offered the toggle. Reusing the
    /// `reload-config` fallback union verbatim keeps one `code` vocabulary across
    /// the whole preview contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<PreviewEncodeFallback>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::PreviewAvailability;
    use serde_json::json;

    fn software_on_a_capable_board() -> PreviewEncoderRealized {
        PreviewEncoderRealized {
            selected_element: Some("hwpreviewenc".into()),
            realized_element: "x264enc".into(),
            mode: PreviewEncodeMode::Software,
            fallback_reason: None,
        }
    }

    #[test]
    fn a_delivered_hardware_preview_selects_and_realizes_the_same_element() {
        let realized = PreviewEncoderRealized {
            selected_element: Some("hwpreviewenc".into()),
            realized_element: "hwpreviewenc".into(),
            mode: PreviewEncodeMode::Hardware,
            fallback_reason: None,
        };
        let v = serde_json::to_value(&realized).unwrap();
        assert_eq!(v["selected_element"], "hwpreviewenc");
        assert_eq!(v["realized_element"], "hwpreviewenc");
        assert_eq!(v["mode"], "hardware");
        assert!(
            v.get("fallback_reason").is_none(),
            "nothing fell back, so nothing is reported"
        );
        let back: PreviewEncoderRealized = serde_json::from_value(v).unwrap();
        assert_eq!(back, realized);
    }

    /// The whole point of keeping two element names: "we would have used
    /// `hwpreviewenc`, we are running `x264enc`, here is why".
    #[test]
    fn a_fallback_keeps_both_element_names_and_the_tagged_reason() {
        for (reason, expected) in [
            (
                PreviewEncodeFallback::FactoryMissing,
                json!({ "code": "factory-missing" }),
            ),
            (
                PreviewEncodeFallback::PropertyFailure {
                    property: "rc-mode".into(),
                },
                json!({ "code": "property-failure", "property": "rc-mode" }),
            ),
        ] {
            let realized = PreviewEncoderRealized {
                fallback_reason: Some(reason),
                ..software_on_a_capable_board()
            };
            let v = serde_json::to_value(&realized).unwrap();
            assert_eq!(v["selected_element"], "hwpreviewenc");
            assert_eq!(v["realized_element"], "x264enc");
            assert_eq!(v["mode"], "software");
            assert_eq!(v["fallback_reason"], expected);
            let back: PreviewEncoderRealized = serde_json::from_value(v).unwrap();
            assert_eq!(back, realized);
        }
    }

    /// A capable board running software because the operator SAID software is not
    /// a fallback — reporting one there would tell them their board failed.
    #[test]
    fn choosing_software_on_a_capable_board_reports_no_fallback() {
        let v = serde_json::to_value(software_on_a_capable_board()).unwrap();
        assert_eq!(v["selected_element"], "hwpreviewenc");
        assert_eq!(v["mode"], "software");
        assert!(v.get("fallback_reason").is_none());
    }

    /// A platform that publishes nothing has no selected element to name, and
    /// still did not "fall back" — there was never an offer to fall back from.
    #[test]
    fn a_platform_with_no_preview_capability_omits_the_selected_element() {
        let realized = PreviewEncoderRealized {
            selected_element: None,
            realized_element: "x264enc".into(),
            mode: PreviewEncodeMode::Software,
            fallback_reason: None,
        };
        let v = serde_json::to_value(&realized).unwrap();
        assert!(v.get("selected_element").is_none());
        assert!(v.get("fallback_reason").is_none());
        assert_eq!(
            v,
            json!({ "realized_element": "x264enc", "mode": "software" }),
            "an incapable board's report carries only what it can honestly state"
        );
    }

    /// The taxonomy this whole todo exists to protect. Three states that all
    /// LOOK like "not hardware preview" and mean completely different things:
    ///
    ///   1. the report is ABSENT — no preview branch, or a legacy engine: unknown
    ///   2. `mode: "software"` — a preview branch exists and encodes in software
    ///   3. `preview_hw_capability: false` — the board publishes no preview encoder
    ///
    /// A consumer that defaults any of these into another either hides a working
    /// toggle or offers one the board cannot honour.
    #[test]
    fn absent_is_not_software_and_software_is_not_missing_capability() {
        // (1) unknown: the status event simply has no such key.
        let unknown: Option<PreviewEncoderRealized> =
            serde_json::from_value(json!(null)).unwrap_or_default();
        assert!(unknown.is_none());

        // (2) software: a report EXISTS and names a software element.
        let software = software_on_a_capable_board();
        assert_eq!(software.mode, PreviewEncodeMode::Software);
        assert!(
            software.selected_element.is_some(),
            "software mode says nothing about capability — this board IS capable"
        );

        // (3) no capability: answered on the idle-safe capability channel, and
        // NOT derivable from (1) or (2).
        let incapable = PreviewAvailability {
            enabled: true,
            port: Some(9997),
            bound: true,
            preview_hw_capability: Some(false),
        };
        assert_eq!(incapable.preview_hw_capability, Some(false));

        // A legacy engine answers neither (1) nor (3) — "unknown", a fourth
        // reading that must never collapse into "false".
        let legacy: PreviewAvailability =
            serde_json::from_value(json!({ "enabled": true, "bound": true })).unwrap();
        assert_eq!(
            legacy.preview_hw_capability, None,
            "an unknown capability is not a denied capability"
        );
    }
}
