//! The offer/answer + ICE-trickle signaling state machine for one remote-preview
//! session (Task 30, ADR-0002 §5) — pure and deterministic.
//!
//! cerastream is the **offerer**: [`SignalingMachine`] validates every transition
//! and turns each accepted [`SignalingInput`] into the host [`SignalingAction`]s
//! to perform. It also defines the typed lifecycle event ([`RemoteSessionEvent`])
//! and failure reason ([`PreviewFailureReason`]) the engine maps onto the IPC
//! `preview` event.

use super::ice::IceCandidate;

/// Why a remote preview session failed (the typed `PreviewSessionFailed` reason).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewFailureReason {
    /// `webrtcbin` reported an ICE connection failure.
    IceFailed,
    /// No ICE-connected transition within `ICE_FAILURE_TIMEOUT_MS`.
    IceTimeout,
    /// This build cannot serve the WebRTC tier at all (compiled without the
    /// `webrtc` feature). Reported so the client ladder DESCENDS to WebCodecs/MSE
    /// on the first dial instead of retrying a rung that can never come up.
    Unsupported,
}

impl PreviewFailureReason {
    /// The stable wire string for the `preview` event `reason`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewFailureReason::IceFailed => "ice_failed",
            PreviewFailureReason::IceTimeout => "ice_timeout",
            PreviewFailureReason::Unsupported => "unsupported",
        }
    }
}

/// A typed remote-session lifecycle event, mapped by the engine onto the IPC
/// `preview` event (`phase`). The `Failed` variant is the `PreviewSessionFailed`
/// the ICE-failure path emits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSessionEvent {
    /// ICE connected — media is flowing to the remote peer.
    Connected { session_id: String },
    /// The session failed and its `webrtcbin` resources must be released.
    Failed {
        session_id: String,
        reason: PreviewFailureReason,
    },
}

impl RemoteSessionEvent {
    /// The IPC `preview` event `phase` string for this event.
    #[must_use]
    pub fn phase(&self) -> &'static str {
        match self {
            RemoteSessionEvent::Connected { .. } => "connected",
            RemoteSessionEvent::Failed { .. } => "failed",
        }
    }

    /// The session this event concerns.
    #[must_use]
    pub fn session_id(&self) -> &str {
        match self {
            RemoteSessionEvent::Connected { session_id }
            | RemoteSessionEvent::Failed { session_id, .. } => session_id,
        }
    }
}

/// The signaling protocol state, from the offerer (cerastream) point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalingState {
    /// Fresh session; `webrtcbin` has not yet produced its offer.
    New,
    /// Local offer created and sent; awaiting the browser's answer.
    AwaitingAnswer,
    /// Remote answer applied; ICE connectivity in progress.
    Negotiating,
    /// ICE connected; media flowing.
    Connected,
    /// Terminal — ICE/negotiation failed.
    Failed,
    /// Terminal — closed by request.
    Closed,
}

impl SignalingState {
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, SignalingState::Failed | SignalingState::Closed)
    }
}

/// A signaling event fed into the [`SignalingMachine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalingInput {
    /// `webrtcbin` produced the local offer SDP.
    LocalOffer(String),
    /// The browser's answer SDP arrived (`signal` `sdp`).
    RemoteAnswer(String),
    /// `webrtcbin` produced a local ICE candidate to forward.
    LocalCandidate(IceCandidate),
    /// The browser trickled an ICE candidate (`signal` `ice`).
    RemoteCandidate(IceCandidate),
    /// `webrtcbin` ICE state reached connected/completed.
    IceConnected,
    /// `webrtcbin` ICE state reached failed.
    IceFailed,
    /// Session close requested.
    Close,
}

/// A side effect the signaling machine asks its host (gst + IPC) to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalingAction {
    /// Forward the offer SDP to the browser (over `preview-session`).
    SendOffer(String),
    /// Apply the remote answer to `webrtcbin` (`set-remote-description`).
    ApplyRemoteAnswer(String),
    /// Forward a local ICE candidate to the browser.
    SendLocalCandidate(IceCandidate),
    /// Add a remote ICE candidate to `webrtcbin` (`add-ice-candidate`).
    ApplyRemoteCandidate(IceCandidate),
    /// Publish a lifecycle event (connected / failed).
    Emit(RemoteSessionEvent),
}

/// A protocol-ordering violation in the signaling machine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalingError {
    /// An input arrived in a state that does not accept it (e.g. an answer before
    /// the offer, or any input after a terminal state).
    #[error("signaling input {input} invalid in state {state:?}")]
    InvalidTransition {
        state: SignalingState,
        input: &'static str,
    },
}

impl SignalingInput {
    fn label(&self) -> &'static str {
        match self {
            SignalingInput::LocalOffer(_) => "local-offer",
            SignalingInput::RemoteAnswer(_) => "remote-answer",
            SignalingInput::LocalCandidate(_) => "local-candidate",
            SignalingInput::RemoteCandidate(_) => "remote-candidate",
            SignalingInput::IceConnected => "ice-connected",
            SignalingInput::IceFailed => "ice-failed",
            SignalingInput::Close => "close",
        }
    }
}

/// The offer/answer + ICE protocol state machine for one remote session. Pure and
/// deterministic: every transition is validated and every accepted input yields
/// the host actions to perform.
#[derive(Debug, Clone)]
pub struct SignalingMachine {
    session_id: String,
    state: SignalingState,
}

impl SignalingMachine {
    #[must_use]
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            state: SignalingState::New,
        }
    }

    #[must_use]
    pub fn state(&self) -> SignalingState {
        self.state
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Advance the machine by one signaling input, returning the host actions for
    /// an accepted input or a typed [`SignalingError`] for an out-of-order one.
    ///
    /// `Close` is always accepted (idempotent stop); ICE candidates are accepted
    /// from the moment the offer is out until the session is terminal (trickle).
    pub fn step(&mut self, input: SignalingInput) -> Result<Vec<SignalingAction>, SignalingError> {
        use SignalingInput as In;
        use SignalingState as S;

        let invalid =
            |state: SignalingState, input: &SignalingInput| SignalingError::InvalidTransition {
                state,
                input: input.label(),
            };

        match (&self.state, &input) {
            (_, In::Close) => {
                self.state = S::Closed;
                Ok(Vec::new())
            }
            (S::New, In::LocalOffer(sdp)) => {
                let sdp = sdp.clone();
                self.state = S::AwaitingAnswer;
                Ok(vec![SignalingAction::SendOffer(sdp)])
            }
            (S::AwaitingAnswer, In::RemoteAnswer(sdp)) => {
                let sdp = sdp.clone();
                self.state = S::Negotiating;
                Ok(vec![SignalingAction::ApplyRemoteAnswer(sdp)])
            }
            (S::AwaitingAnswer | S::Negotiating | S::Connected, In::LocalCandidate(c)) => {
                Ok(vec![SignalingAction::SendLocalCandidate(c.clone())])
            }
            (S::AwaitingAnswer | S::Negotiating | S::Connected, In::RemoteCandidate(c)) => {
                Ok(vec![SignalingAction::ApplyRemoteCandidate(c.clone())])
            }
            (S::Negotiating, In::IceConnected) => {
                self.state = S::Connected;
                Ok(vec![SignalingAction::Emit(RemoteSessionEvent::Connected {
                    session_id: self.session_id.clone(),
                })])
            }
            (S::Connected, In::IceConnected) => Ok(Vec::new()),
            // `New` included: webrtcbin can fire an ICE failure before the offer
            // is produced (startup race) — that must reach `Failed` for prompt
            // cleanup, not bounce as InvalidTransition and wait for the deadline.
            (S::New | S::AwaitingAnswer | S::Negotiating | S::Connected, In::IceFailed) => {
                self.state = S::Failed;
                Ok(vec![SignalingAction::Emit(RemoteSessionEvent::Failed {
                    session_id: self.session_id.clone(),
                    reason: PreviewFailureReason::IceFailed,
                })])
            }
            (state, input) => Err(invalid(*state, input)),
        }
    }

    /// Force the session to [`SignalingState::Failed`] on an ICE timeout, emitting
    /// the typed `PreviewSessionFailed`. Returns `None` if already terminal or
    /// already connected (the deadline is disarmed once connected).
    pub fn fail_on_timeout(&mut self) -> Option<RemoteSessionEvent> {
        if self.state.is_terminal() || self.state == SignalingState::Connected {
            return None;
        }
        self.state = SignalingState::Failed;
        Some(RemoteSessionEvent::Failed {
            session_id: self.session_id.clone(),
            reason: PreviewFailureReason::IceTimeout,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive_to_connected(m: &mut SignalingMachine) {
        m.step(SignalingInput::LocalOffer("v=0 offer".into()))
            .unwrap();
        m.step(SignalingInput::RemoteAnswer("v=0 answer".into()))
            .unwrap();
        m.step(SignalingInput::IceConnected).unwrap();
    }

    #[test]
    fn signaling_happy_path_offer_answer_ice() {
        let mut m = SignalingMachine::new("rtc-0");
        assert_eq!(m.state(), SignalingState::New);

        let a = m.step(SignalingInput::LocalOffer("OFFER".into())).unwrap();
        assert_eq!(a, vec![SignalingAction::SendOffer("OFFER".into())]);
        assert_eq!(m.state(), SignalingState::AwaitingAnswer);

        let a = m
            .step(SignalingInput::RemoteAnswer("ANSWER".into()))
            .unwrap();
        assert_eq!(a, vec![SignalingAction::ApplyRemoteAnswer("ANSWER".into())]);
        assert_eq!(m.state(), SignalingState::Negotiating);

        let a = m.step(SignalingInput::IceConnected).unwrap();
        assert_eq!(
            a,
            vec![SignalingAction::Emit(RemoteSessionEvent::Connected {
                session_id: "rtc-0".into()
            })]
        );
        assert_eq!(m.state(), SignalingState::Connected);
    }

    #[test]
    fn ice_candidates_trickle_both_ways_after_offer() {
        let mut m = SignalingMachine::new("rtc-0");
        m.step(SignalingInput::LocalOffer("o".into())).unwrap();

        let local = IceCandidate::new(0, "candidate:1 1 udp ...");
        let a = m
            .step(SignalingInput::LocalCandidate(local.clone()))
            .unwrap();
        assert_eq!(a, vec![SignalingAction::SendLocalCandidate(local)]);

        let remote = IceCandidate::new(0, "candidate:2 1 udp ...");
        let a = m
            .step(SignalingInput::RemoteCandidate(remote.clone()))
            .unwrap();
        assert_eq!(a, vec![SignalingAction::ApplyRemoteCandidate(remote)]);
    }

    #[test]
    fn answer_before_offer_is_a_typed_protocol_error() {
        let mut m = SignalingMachine::new("rtc-0");
        let err = m
            .step(SignalingInput::RemoteAnswer("a".into()))
            .unwrap_err();
        assert_eq!(
            err,
            SignalingError::InvalidTransition {
                state: SignalingState::New,
                input: "remote-answer",
            }
        );
        // Candidates before the offer are also rejected.
        assert!(m
            .step(SignalingInput::RemoteCandidate(IceCandidate::new(0, "c")))
            .is_err());
    }

    #[test]
    fn ice_failed_in_new_reaches_failed_not_invalid_transition() {
        // webrtcbin can report ICE failure before the offer exists (startup
        // race); the machine must land in Failed with the typed event so the
        // session is cleaned up promptly instead of waiting out the deadline.
        let mut m = SignalingMachine::new("rtc-pre");
        let actions = m.step(SignalingInput::IceFailed).expect("must transition");
        assert_eq!(m.state(), SignalingState::Failed);
        assert_eq!(
            actions,
            vec![SignalingAction::Emit(RemoteSessionEvent::Failed {
                session_id: "rtc-pre".into(),
                reason: PreviewFailureReason::IceFailed,
            })]
        );
    }

    #[test]
    fn ice_failed_emits_typed_failure_event() {
        let mut m = SignalingMachine::new("rtc-7");
        m.step(SignalingInput::LocalOffer("o".into())).unwrap();
        m.step(SignalingInput::RemoteAnswer("a".into())).unwrap();
        let a = m.step(SignalingInput::IceFailed).unwrap();
        assert_eq!(
            a,
            vec![SignalingAction::Emit(RemoteSessionEvent::Failed {
                session_id: "rtc-7".into(),
                reason: PreviewFailureReason::IceFailed,
            })]
        );
        assert_eq!(m.state(), SignalingState::Failed);
    }

    #[test]
    fn close_is_accepted_from_any_state_and_is_terminal() {
        for setup in [
            SignalingState::New,
            SignalingState::AwaitingAnswer,
            SignalingState::Connected,
        ] {
            let mut m = SignalingMachine::new("rtc-0");
            match setup {
                SignalingState::AwaitingAnswer => {
                    m.step(SignalingInput::LocalOffer("o".into())).unwrap();
                }
                SignalingState::Connected => drive_to_connected(&mut m),
                _ => {}
            }
            let a = m.step(SignalingInput::Close).unwrap();
            assert!(a.is_empty());
            assert_eq!(m.state(), SignalingState::Closed);
            // No input is accepted after a terminal state (except idempotent close).
            assert!(m.step(SignalingInput::IceConnected).is_err());
        }
    }

    #[test]
    fn failure_reason_strings_are_stable() {
        assert_eq!(PreviewFailureReason::IceFailed.as_str(), "ice_failed");
        assert_eq!(PreviewFailureReason::IceTimeout.as_str(), "ice_timeout");
    }
}
