//! The `[preview]` config table.
//!
//! Split out of [`super`] so the preview surface can grow without pushing the
//! parent module past its pure-LOC ceiling; the types are re-exported from
//! `crate::config`, so this move is invisible to every caller.

use serde::{Deserialize, Serialize};

/// Concurrent remote-preview sessions allowed by default.
pub const DEF_MAX_REMOTE_PREVIEWS: usize = 2;

/// Default TCP port for the local preview WebSocket server.
pub const DEF_PREVIEW_PORT: u16 = 9997;

/// Delivery tier the engine offers a preview consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewTier {
    #[default]
    Webcodecs,
    Webrtc,
}

/// Which encoder the LIVE preview branch is asked to use.
///
/// `software` (the default) is the portable `x264enc` path and the only setting
/// that is guaranteed to work on every board. `hardware` asks the engine to use
/// the encoder its platform publishes as a spare preview session; when that
/// platform publishes none, or the element is not installed, or it rejects the
/// declared properties, the branch falls back to software and reports why.
///
/// **The preview encoder is fixed when the session graph is built**, so a change
/// takes effect on the NEXT stream session — never mid-stream. That is why the
/// mutation rides the idle-safe `reload-config` surface and not `change-config`.
///
/// The IDLE preview pipeline is deliberately unaffected: it stays software so it
/// can never contend for the single hardware encode session the program path may
/// want (see `docs/notes/hardware-preview-encode.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewEncodeMode {
    /// Portable software `x264enc`.
    #[default]
    Software,
    /// The platform's published preview encoder, when it has one.
    Hardware,
}

impl PreviewEncodeMode {
    /// `skip_serializing_if` predicate: an untouched (software) selection writes
    /// no key, so migrating a config written before this field existed stays
    /// byte-identical. Matches [`super::RecoveryConfig`] / [`super::PlatformConfig`].
    #[must_use]
    fn is_default(&self) -> bool {
        matches!(self, PreviewEncodeMode::Software)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewConfig {
    pub enabled: bool,
    /// TCP port for the local preview WebSocket server. `None`/`0` skips the bind
    /// (as does `enabled = false`); defaults to [`DEF_PREVIEW_PORT`]. Additive
    /// (Todo 13) — an old config without the key keeps the default via serde.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub tier: PreviewTier,
    /// STUN URI for the remote (webrtc) tier. Defaults to `None` — host-ICE-only,
    /// no STUN (ADR-0006 §5, the LAN policy). An explicit URI is possible for a
    /// non-LAN experiment but is never a default and never shipped on.
    pub stun_server: Option<String>,
    /// Concurrent remote-preview cap; a request past it is a typed rejection.
    pub max_remote_sessions: usize,
    /// Live-preview encoder selection. The persistent fact the next session build
    /// reads; mutated through the idle-safe `reload-config` surface. Additive — an
    /// old config without the key keeps [`PreviewEncodeMode::Software`], and the
    /// default writes no key, so serialization stays byte-stable.
    #[serde(skip_serializing_if = "PreviewEncodeMode::is_default")]
    pub preview_encode: PreviewEncodeMode,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: Some(DEF_PREVIEW_PORT),
            tier: PreviewTier::default(),
            stun_server: None,
            max_remote_sessions: DEF_MAX_REMOTE_PREVIEWS,
            preview_encode: PreviewEncodeMode::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// Hardware preview is OFF unless a config says otherwise — the whole point
    /// of shipping the capability dark.
    #[test]
    fn preview_encode_defaults_to_software() {
        assert_eq!(
            PreviewConfig::default().preview_encode,
            PreviewEncodeMode::Software
        );
        assert_eq!(
            Config::default().preview.preview_encode,
            PreviewEncodeMode::Software
        );
    }

    /// A config written before this key existed must still load, and must load
    /// as software — never as "whatever the board can do".
    #[test]
    fn a_config_without_the_key_stays_software() {
        let cfg = Config::from_toml_str("[preview]\nenabled = true\n").expect("legacy config");
        assert_eq!(cfg.preview.preview_encode, PreviewEncodeMode::Software);
    }

    #[test]
    fn hardware_round_trips_through_toml() {
        let cfg = Config::from_toml_str("[preview]\npreview_encode = \"hardware\"\n")
            .expect("hardware config");
        assert_eq!(cfg.preview.preview_encode, PreviewEncodeMode::Hardware);
        let round_tripped =
            Config::from_toml_str(&cfg.to_toml_string().expect("serialize")).expect("reparse");
        assert_eq!(
            round_tripped.preview.preview_encode,
            PreviewEncodeMode::Hardware
        );
    }

    /// An unknown token is a typed parse error, never a silent software default —
    /// the same present-but-invalid rule the rest of the schema follows.
    #[test]
    fn an_unknown_token_is_rejected() {
        assert!(Config::from_toml_str("[preview]\npreview_encode = \"vaapi\"\n").is_err());
    }

    /// Migrating a config written before this field existed must not start
    /// writing a key the operator never set — the byte-stability rule the
    /// `[recovery]` and `[platform]` sections already follow.
    #[test]
    fn the_default_selection_writes_no_key() {
        let toml = Config::default().to_toml_string().expect("serialize");
        assert!(
            !toml.contains("preview_encode"),
            "an untouched config must serialize byte-identically to a pre-field one"
        );
        let mut cfg = Config::default();
        cfg.preview.preview_encode = PreviewEncodeMode::Hardware;
        assert!(cfg
            .to_toml_string()
            .expect("serialize")
            .contains("preview_encode = \"hardware\""));
    }
}
