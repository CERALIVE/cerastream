//! The on-demand remote-preview session registry (Task 30, ADR-0002 §5): the
//! concurrent-session **cap** and the per-session ICE-failure deadline that turns
//! an unreachable peer into a typed [`RemoteSessionEvent::Failed`].
//!
//! [`RemoteSessionManager`] owns each session's [`SignalingMachine`], rejects a
//! request past the cap with a typed [`RemoteSessionError::RejectedLimit`], and
//! arms the [`ICE_FAILURE_TIMEOUT_MS`] deadline so a stalled session fails within
//! the 30 s budget.

use std::collections::BTreeMap;

use super::ice::StunConfig;
use super::signaling::{
    RemoteSessionEvent, SignalingAction, SignalingError, SignalingInput, SignalingMachine,
    SignalingState,
};

/// How long a session may spend reaching ICE-connected before it is declared a
/// typed failure (`PreviewSessionFailed`). The task budget is 30 s.
pub const ICE_FAILURE_TIMEOUT_MS: u64 = 30_000;

/// Default ceiling on concurrent remote preview sessions. A request past this is
/// a typed [`RemoteSessionError::RejectedLimit`].
pub const DEFAULT_MAX_REMOTE_SESSIONS: usize = 2;

/// A typed remote-session error surfaced to the control plane.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteSessionError {
    /// The concurrent-session cap is reached — a 3rd session with the default cap
    /// of two. This is the typed `REJECTED_LIMIT` the session cap enforces.
    #[error("remote preview session limit reached (max {max})")]
    RejectedLimit { max: usize },
    /// A `signal`/`stop` referenced an unknown (or already-closed) session.
    #[error("unknown remote preview session: {0}")]
    UnknownSession(String),
    /// A signaling input was out of order for the session's state.
    #[error(transparent)]
    Signaling(#[from] SignalingError),
}

struct RemoteSession {
    machine: SignalingMachine,
    stun: StunConfig,
    ice_deadline_ms: Option<u64>,
}

/// The on-demand registry of remote preview sessions. Enforces the concurrent
/// cap, owns each session's [`SignalingMachine`], and arms the per-session ICE
/// deadline that turns an unreachable peer into a typed failure.
pub struct RemoteSessionManager {
    sessions: BTreeMap<String, RemoteSession>,
    max_sessions: usize,
    next: u64,
}

impl Default for RemoteSessionManager {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_MAX_REMOTE_SESSIONS)
    }
}

impl RemoteSessionManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A manager with an explicit concurrent-session cap.
    #[must_use]
    pub fn with_capacity(max_sessions: usize) -> Self {
        Self {
            sessions: BTreeMap::new(),
            max_sessions,
            next: 0,
        }
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.max_sessions
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    /// Open a new remote session, arming its ICE deadline at `now_ms`.
    ///
    /// # Errors
    /// [`RemoteSessionError::RejectedLimit`] when the cap is already reached (the
    /// typed `REJECTED_LIMIT`).
    pub fn open(&mut self, stun: StunConfig, now_ms: u64) -> Result<String, RemoteSessionError> {
        if self.sessions.len() >= self.max_sessions {
            return Err(RemoteSessionError::RejectedLimit {
                max: self.max_sessions,
            });
        }
        let id = format!("rtc-{}", self.next);
        self.next += 1;
        self.sessions.insert(
            id.clone(),
            RemoteSession {
                machine: SignalingMachine::new(id.clone()),
                stun,
                ice_deadline_ms: Some(now_ms + ICE_FAILURE_TIMEOUT_MS),
            },
        );
        Ok(id)
    }

    /// Drop a session and release its slot. Idempotent: closing an unknown/closed
    /// session is `false`, never an error.
    pub fn close(&mut self, id: &str) -> bool {
        self.sessions.remove(id).is_some()
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.sessions.contains_key(id)
    }

    #[must_use]
    pub fn state(&self, id: &str) -> Option<SignalingState> {
        self.sessions.get(id).map(|s| s.machine.state())
    }

    #[must_use]
    pub fn stun(&self, id: &str) -> Option<&StunConfig> {
        self.sessions.get(id).map(|s| &s.stun)
    }

    /// Feed a signaling input to a session. Disarms the ICE deadline when the
    /// session reaches connected or terminal.
    ///
    /// # Errors
    /// [`RemoteSessionError::UnknownSession`] for an unknown id;
    /// [`RemoteSessionError::Signaling`] for an out-of-order input.
    pub fn signal(
        &mut self,
        id: &str,
        input: SignalingInput,
    ) -> Result<Vec<SignalingAction>, RemoteSessionError> {
        let session = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| RemoteSessionError::UnknownSession(id.to_string()))?;
        let actions = session.machine.step(input)?;
        let state = session.machine.state();
        if state == SignalingState::Connected || state.is_terminal() {
            session.ice_deadline_ms = None;
        }
        Ok(actions)
    }

    /// Sweep for ICE deadlines that have elapsed at `now_ms`, failing each lapsed
    /// session and returning the typed `PreviewSessionFailed` events. The failed
    /// sessions stay in the map (state `Failed`) so the host can release their
    /// `webrtcbin` resources and then [`close`](Self::close) them.
    pub fn poll_ice_timeouts(&mut self, now_ms: u64) -> Vec<RemoteSessionEvent> {
        let mut events = Vec::new();
        for session in self.sessions.values_mut() {
            let Some(deadline) = session.ice_deadline_ms else {
                continue;
            };
            if now_ms < deadline {
                continue;
            }
            session.ice_deadline_ms = None;
            if let Some(event) = session.machine.fail_on_timeout() {
                events.push(event);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::super::signaling::PreviewFailureReason;
    use super::*;

    #[test]
    fn manager_enforces_the_session_cap_with_typed_rejected_limit() {
        let mut mgr = RemoteSessionManager::new();
        assert_eq!(mgr.capacity(), DEFAULT_MAX_REMOTE_SESSIONS);

        let a = mgr.open(StunConfig::default(), 0).unwrap();
        let b = mgr.open(StunConfig::default(), 0).unwrap();
        assert_eq!(mgr.active_count(), 2);
        assert_ne!(a, b);

        // The 3rd concurrent request is the typed REJECTED_LIMIT.
        let err = mgr.open(StunConfig::default(), 0).unwrap_err();
        assert_eq!(err, RemoteSessionError::RejectedLimit { max: 2 });

        // Closing one frees a slot; a new session is then admitted.
        assert!(mgr.close(&a));
        assert_eq!(mgr.active_count(), 1);
        let _c = mgr.open(StunConfig::default(), 0).unwrap();
        assert_eq!(mgr.active_count(), 2);
    }

    #[test]
    fn manager_close_is_idempotent() {
        let mut mgr = RemoteSessionManager::new();
        let id = mgr.open(StunConfig::default(), 0).unwrap();
        assert!(mgr.close(&id));
        assert!(!mgr.close(&id));
    }

    #[test]
    fn manager_routes_signals_and_rejects_unknown_sessions() {
        let mut mgr = RemoteSessionManager::with_capacity(1);
        let id = mgr.open(StunConfig::new("stun://s:1"), 0).unwrap();
        assert_eq!(
            mgr.stun(&id).and_then(StunConfig::server_uri),
            Some("stun://s:1")
        );

        let actions = mgr
            .signal(&id, SignalingInput::LocalOffer("o".into()))
            .unwrap();
        assert_eq!(actions, vec![SignalingAction::SendOffer("o".into())]);
        assert_eq!(mgr.state(&id), Some(SignalingState::AwaitingAnswer));

        let err = mgr.signal("rtc-999", SignalingInput::Close).unwrap_err();
        assert_eq!(err, RemoteSessionError::UnknownSession("rtc-999".into()));
    }

    #[test]
    fn ice_deadline_fails_an_unreachable_session_within_the_budget() {
        let mut mgr = RemoteSessionManager::new();
        let id = mgr.open(StunConfig::disabled(), 1_000).unwrap();
        mgr.signal(&id, SignalingInput::LocalOffer("o".into()))
            .unwrap();

        // Before the deadline: no failure.
        assert!(mgr
            .poll_ice_timeouts(1_000 + ICE_FAILURE_TIMEOUT_MS - 1)
            .is_empty());

        // At the deadline: a single typed PreviewSessionFailed(ice_timeout).
        let events = mgr.poll_ice_timeouts(1_000 + ICE_FAILURE_TIMEOUT_MS);
        assert_eq!(
            events,
            vec![RemoteSessionEvent::Failed {
                session_id: id.clone(),
                reason: PreviewFailureReason::IceTimeout,
            }]
        );
        assert_eq!(mgr.state(&id), Some(SignalingState::Failed));
        assert_eq!(events[0].phase(), "failed");

        // The deadline is disarmed — no duplicate failure on a later sweep.
        assert!(mgr
            .poll_ice_timeouts(1_000 + 10 * ICE_FAILURE_TIMEOUT_MS)
            .is_empty());
    }

    #[test]
    fn connected_session_is_not_failed_by_the_ice_deadline() {
        let mut mgr = RemoteSessionManager::new();
        let id = mgr.open(StunConfig::default(), 0).unwrap();
        mgr.signal(&id, SignalingInput::LocalOffer("o".into()))
            .unwrap();
        mgr.signal(&id, SignalingInput::RemoteAnswer("a".into()))
            .unwrap();
        mgr.signal(&id, SignalingInput::IceConnected).unwrap();

        // Sweeping well past the budget leaves a connected session untouched.
        assert!(mgr
            .poll_ice_timeouts(100 * ICE_FAILURE_TIMEOUT_MS)
            .is_empty());
        assert_eq!(mgr.state(&id), Some(SignalingState::Connected));
    }
}
