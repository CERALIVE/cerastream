//! Live-preview encoder selection on the wire: the requested mode, and the
//! machine-stable reason a hardware request resolved to software anyway.
//!
//! Split out of [`super`] because both types are shared across surfaces — the
//! mode is set through `reload-config`, and the fallback reason is reported on
//! stream status. Re-exported from `messages`, so no import path changed.

use serde::{Deserialize, Serialize};

/// Which encoder the LIVE preview branch is asked to use.
///
/// Mirrors `cerastream_core::config::PreviewEncodeMode` — the persistent fact in
/// the engine's own config. The two are separate types on purpose: this crate is
/// the public contract and deliberately does not depend on `cerastream-core`
/// (see the note in `Cargo.toml`). A lockstep test in the engine binary asserts
/// the two vocabularies stay identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewEncodeMode {
    /// Portable software `x264enc` — the default, and the only universally
    /// available option.
    #[default]
    Software,
    /// The platform's published preview encoder, when it has one.
    Hardware,
}

/// Why a `hardware` preview request is encoding in software anyway.
///
/// A tagged union so a consumer can branch on `code` and still receive the
/// detail a code carries — `property-failure` names the property that was
/// refused, which is the difference between "hardware preview is broken" and
/// "this image's encoder plugin does not take `rc-mode`".
///
/// Absent (rather than a `None` code) when there is nothing to report: the
/// operator asked for software, or hardware was asked for and delivered. A
/// platform that publishes no preview encoder at all is NOT a fallback either —
/// the toggle is never offered there, so there is no request to fall back from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum PreviewEncodeFallback {
    /// The platform publishes a preview encoder, but its GStreamer factory is
    /// not installed in this image.
    FactoryMissing,
    /// The factory is installed but refused a property the platform's descriptor
    /// declares — either the element class has no such property, or the declared
    /// value does not parse into its type.
    PropertyFailure {
        /// The property the element refused.
        property: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wire shape downstream consumers pin. Changing either tag renames a
    /// public contract.
    #[test]
    fn fallback_reasons_carry_a_code_tag_and_their_detail() {
        assert_eq!(
            serde_json::to_value(PreviewEncodeFallback::FactoryMissing).unwrap(),
            json!({ "code": "factory-missing" })
        );
        assert_eq!(
            serde_json::to_value(PreviewEncodeFallback::PropertyFailure {
                property: "rc-mode".to_string()
            })
            .unwrap(),
            json!({ "code": "property-failure", "property": "rc-mode" })
        );
    }

    #[test]
    fn fallback_reasons_round_trip() {
        for reason in [
            PreviewEncodeFallback::FactoryMissing,
            PreviewEncodeFallback::PropertyFailure {
                property: "bps".to_string(),
            },
        ] {
            let wire = serde_json::to_value(&reason).unwrap();
            let back: PreviewEncodeFallback = serde_json::from_value(wire).unwrap();
            assert_eq!(back, reason);
        }
    }

    #[test]
    fn the_mode_is_a_lowercase_token_and_defaults_to_software() {
        assert_eq!(PreviewEncodeMode::default(), PreviewEncodeMode::Software);
        assert_eq!(
            serde_json::to_value(PreviewEncodeMode::Hardware).unwrap(),
            json!("hardware")
        );
        let parsed: PreviewEncodeMode = serde_json::from_value(json!("software")).unwrap();
        assert_eq!(parsed, PreviewEncodeMode::Software);
    }
}
