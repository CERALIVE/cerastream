//! The per-tier decoder-init cache the preview server replays to consumers that
//! join a leg which is already producing.

use super::framing::CodecConfig;
use super::session::PreviewTier;

/// The decoder-init message the RUNNING leg published, replayed to consumers that
/// join it warm.
///
/// `broadcast` never replays to a receiver that subscribed late, and a leg
/// publishes its `Config` once, at start. WebCodecs survives that — the server
/// rebuilds a config from the next keyframe — but MSE has no such path: its
/// `sent_config` can ONLY be set by an explicit `Config`, so a warm joiner drops
/// every fMP4 segment and hangs on "Connecting…" with no error.
///
/// Cleared when the leg is (re)activated and when it is torn down, so a cached
/// config can never outlive the pipeline that produced it. That is also why this
/// cache alone cannot serve a dial into an ALREADY-STREAMING session — the
/// publisher there outlives the clear, so its init arrives instead on the
/// activation itself ([`super::leg_control::PreviewActivation::Resumed`]).
#[derive(Debug, Default)]
pub(super) struct ConfigCache {
    webcodecs: Option<CodecConfig>,
    mse: Option<CodecConfig>,
}

impl ConfigCache {
    pub(super) fn record(&mut self, cfg: &CodecConfig) {
        match cfg {
            CodecConfig::WebCodecs { .. } => self.webcodecs = Some(cfg.clone()),
            CodecConfig::Mse { .. } => self.mse = Some(cfg.clone()),
        }
    }

    pub(super) fn take_for(&self, tier: PreviewTier) -> Option<CodecConfig> {
        match tier {
            PreviewTier::WebCodecs => self.webcodecs.clone(),
            PreviewTier::Mse => self.mse.clone(),
            PreviewTier::Webrtc => None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.webcodecs = None;
        self.mse = None;
    }
}
