//! Preview session lifecycle: a registry of on-demand consumers sharing one
//! encode leg. The leg is [`LegState::Idle`] until the first session starts and
//! returns to idle when the last one stops — the basis for "no preview session ⇒
//! preview encoder is not PLAYING".

use std::collections::BTreeMap;

/// Delivery tier requested per session (ADR-0002, ADR-0006 §2). The WS `start`
/// frame selects one; `Webrtc` drives the `webrtcbin` remote tier off the same
/// shared encode leg (its live media path is behind the `webrtc` feature).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewTier {
    /// WebCodecs over WebSocket: Annex-B access units + an `avcC` description.
    WebCodecs,
    /// MSE fallback: fragmented-MP4 init + media segments.
    Mse,
    /// WebRTC remote tier: `webrtcbin` offer/answer + trickle ICE over the WS.
    Webrtc,
}

impl PreviewTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewTier::WebCodecs => "webcodecs",
            PreviewTier::Mse => "mse",
            PreviewTier::Webrtc => "webrtc",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "webcodecs" => Some(PreviewTier::WebCodecs),
            "mse" => Some(PreviewTier::Mse),
            "webrtc" => Some(PreviewTier::Webrtc),
            _ => None,
        }
    }
}

/// Opaque, monotonically issued session identifier (`prev-<n>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(String);

impl SessionId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether the shared encode leg should be running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegState {
    /// No consumers — the preview encoder must not be PLAYING (zero idle cost).
    Idle,
    /// At least one consumer — the preview encoder runs.
    Active,
}

/// Tracks the set of live preview sessions and derives the shared leg state.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    sessions: BTreeMap<SessionId, PreviewTier>,
    next: u64,
}

impl SessionRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new consumer and return its id. The first session flips the leg
    /// from [`LegState::Idle`] to [`LegState::Active`].
    pub fn start(&mut self, tier: PreviewTier) -> SessionId {
        let id = SessionId(format!("prev-{}", self.next));
        self.next += 1;
        self.sessions.insert(id.clone(), tier);
        id
    }

    /// Drop a consumer. Idempotent: stopping an unknown/closed session is `false`,
    /// never an error. Removing the last session returns the leg to idle.
    pub fn stop(&mut self, id: &SessionId) -> bool {
        self.sessions.remove(id).is_some()
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    #[must_use]
    pub fn leg_state(&self) -> LegState {
        if self.sessions.is_empty() {
            LegState::Idle
        } else {
            LegState::Active
        }
    }

    #[must_use]
    pub fn tier(&self, id: &SessionId) -> Option<PreviewTier> {
        self.sessions.get(id).copied()
    }

    #[must_use]
    pub fn contains(&self, id: &SessionId) -> bool {
        self.sessions.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_round_trips() {
        for t in [
            PreviewTier::WebCodecs,
            PreviewTier::Mse,
            PreviewTier::Webrtc,
        ] {
            assert_eq!(PreviewTier::parse(t.as_str()), Some(t));
        }
        assert_eq!(PreviewTier::parse("bogus"), None);
    }

    #[test]
    fn leg_idles_until_first_session() {
        let mut r = SessionRegistry::new();
        assert_eq!(r.leg_state(), LegState::Idle);
        assert_eq!(r.active_count(), 0);

        let a = r.start(PreviewTier::WebCodecs);
        assert_eq!(r.leg_state(), LegState::Active);
        assert!(r.contains(&a));
        assert_eq!(r.tier(&a), Some(PreviewTier::WebCodecs));
    }

    #[test]
    fn multiple_consumers_share_one_leg() {
        let mut r = SessionRegistry::new();
        let a = r.start(PreviewTier::WebCodecs);
        let b = r.start(PreviewTier::Mse);
        assert_ne!(a, b, "session ids are unique");
        assert_eq!(r.active_count(), 2);
        assert_eq!(r.leg_state(), LegState::Active);

        // One consumer leaving keeps the shared leg active.
        assert!(r.stop(&a));
        assert_eq!(r.leg_state(), LegState::Active);
        // The last consumer leaving returns the leg to idle.
        assert!(r.stop(&b));
        assert_eq!(r.leg_state(), LegState::Idle);
    }

    #[test]
    fn stop_is_idempotent() {
        let mut r = SessionRegistry::new();
        let a = r.start(PreviewTier::WebCodecs);
        assert!(r.stop(&a));
        assert!(!r.stop(&a), "second stop is a no-op, not an error");
    }
}
