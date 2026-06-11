//! Attach-on-demand WebRTC remote-preview consumer (Task 30, ADR-0002 §5 remote
//! tier).
//!
//! The remote tier shares Task 27's encode leg: the same H.264 access units the
//! WebCodecs WebSocket server fans out also feed a `webrtcbin` sender, so a remote
//! browser peer gets video without a second encode. A consumer is created **only**
//! when a remote `preview-session` is requested over the control channel, and all
//! of its `webrtcbin` resources are released when the session ends (zero idle
//! cost, no leaked elements).
//!
//! cerastream is the **offerer**: `webrtcbin` produces the offer, the browser
//! answers, and ICE candidates trickle both ways over the existing JSON-RPC
//! control channel (`preview-session` `signal`). This module owns:
//!   * [`StunConfig`] — STUN from the unified config (default public STUN; **TURN
//!     is explicitly out of v1**, see [`StunConfig`]).
//!   * [`SignalingMachine`] — the offer/answer + ICE protocol state machine (pure).
//!   * [`RemoteSessionManager`] — the on-demand session registry with the
//!     concurrent-session **cap** (a 3rd session is a typed
//!     [`RemoteSessionError::RejectedLimit`]).
//!   * the ICE-failure deadline ([`ICE_FAILURE_TIMEOUT_MS`]) that turns an
//!     unreachable peer into a typed [`RemoteSessionEvent::Failed`]
//!     (`PreviewSessionFailed`) within 30 s.
//!
//! The live `webrtcbin` element wiring lives in the `gst`/`webrtc`-gated
//! submodule ([`WebrtcConsumer`]); everything above is pure and unit-tested with
//! no GStreamer present.

use std::collections::BTreeMap;

/// The default public STUN server (Google's well-known endpoint). Used when the
/// unified config does not pin a STUN server.
pub const DEFAULT_STUN_SERVER: &str = "stun://stun.l.google.com:19302";

/// How long a session may spend reaching ICE-connected before it is declared a
/// typed failure (`PreviewSessionFailed`). The task budget is 30 s.
pub const ICE_FAILURE_TIMEOUT_MS: u64 = 30_000;

/// Default ceiling on concurrent remote preview sessions. A request past this is
/// a typed [`RemoteSessionError::RejectedLimit`].
pub const DEFAULT_MAX_REMOTE_SESSIONS: usize = 2;

/// STUN configuration for the remote-preview `webrtcbin`.
///
/// **TURN is intentionally out of v1** — there is no TURN field and none is
/// wired. v1 covers same-NAT / STUN-reflexive LAN reachability only; relayed
/// (TURN) connectivity is a documented follow-on, not a silent default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunConfig {
    server: Option<String>,
}

impl Default for StunConfig {
    fn default() -> Self {
        Self {
            server: Some(DEFAULT_STUN_SERVER.to_string()),
        }
    }
}

impl StunConfig {
    /// A config pinning an explicit STUN URI (`stun://host:port`).
    #[must_use]
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: Some(server.into()),
        }
    }

    /// A config with no STUN server: host-candidate-only (the unreachable-peer
    /// path the ICE-failure test exercises).
    #[must_use]
    pub fn disabled() -> Self {
        Self { server: None }
    }

    /// The STUN URI `webrtcbin`'s `stun-server` property is set to, if any.
    #[must_use]
    pub fn server_uri(&self) -> Option<&str> {
        self.server.as_deref()
    }
}

/// A trickled ICE candidate, as carried in `preview-session` `signal` (`ice`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    /// The m-line index the candidate belongs to.
    pub sdp_m_line_index: u32,
    /// The SDP `candidate:` attribute value.
    pub candidate: String,
}

impl IceCandidate {
    #[must_use]
    pub fn new(sdp_m_line_index: u32, candidate: impl Into<String>) -> Self {
        Self {
            sdp_m_line_index,
            candidate: candidate.into(),
        }
    }
}

/// Why a remote preview session failed (the typed `PreviewSessionFailed` reason).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewFailureReason {
    /// `webrtcbin` reported an ICE connection failure.
    IceFailed,
    /// No ICE-connected transition within [`ICE_FAILURE_TIMEOUT_MS`].
    IceTimeout,
}

impl PreviewFailureReason {
    /// The stable wire string for the `preview` event `reason`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewFailureReason::IceFailed => "ice_failed",
            PreviewFailureReason::IceTimeout => "ice_timeout",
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

#[cfg(feature = "webrtc")]
pub use live::{WebrtcConsumer, WebrtcConsumerError, WEBRTC_ELEMENT_NAMES};

#[cfg(feature = "webrtc")]
mod live {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;
    use gstreamer_sdp as gst_sdp;
    use gstreamer_webrtc as gst_webrtc;

    use super::{IceCandidate, StunConfig};
    use crate::preview::framing::AccessUnit;

    /// The names the consumer's `webrtcbin` sub-pipeline elements carry, so a test
    /// can assert attach (all present) and detach (all gone) by introspection.
    pub const WEBRTC_ELEMENT_NAMES: [&str; 4] = [
        "webrtc_appsrc",
        "webrtc_inparse",
        "webrtc_pay",
        "webrtc_bin",
    ];

    /// A failure building or driving the live `webrtcbin` consumer.
    #[derive(Debug, Clone, thiserror::Error)]
    pub enum WebrtcConsumerError {
        /// A required GStreamer element (notably `webrtcbin`) is not installed.
        #[error("required GStreamer element '{0}' is not installed")]
        MissingElement(String),
        /// A GStreamer build/link/state operation failed.
        #[error("webrtc consumer: {0}")]
        Gst(String),
    }

    fn make(factory: &str, name: &str) -> Result<gst::Element, WebrtcConsumerError> {
        if gst::ElementFactory::find(factory).is_none() {
            return Err(WebrtcConsumerError::MissingElement(factory.to_string()));
        }
        gst::ElementFactory::make(factory)
            .name(name)
            .build()
            .map_err(|e| WebrtcConsumerError::Gst(format!("build '{factory}': {e}")))
    }

    /// The live `webrtcbin` consumer: a self-contained
    /// `appsrc → h264parse → rtph264pay → webrtcbin` sub-pipeline fed by Task 27's
    /// shared access-unit stream (no second encode). cerastream is the offerer.
    /// Dropping the consumer (or [`detach`](Self::detach)) brings the pipeline to
    /// `Null`, removing every `webrtcbin` element from the running graph.
    pub struct WebrtcConsumer {
        pipeline: gst::Pipeline,
        appsrc: gst_app::AppSrc,
        webrtcbin: gst::Element,
    }

    impl WebrtcConsumer {
        /// Build and start the consumer's sub-pipeline, applying the STUN config.
        ///
        /// # Errors
        /// [`WebrtcConsumerError::MissingElement`] when `webrtcbin` (or another
        /// element) is absent; [`WebrtcConsumerError::Gst`] on a build/link/state
        /// failure.
        pub fn attach(stun: &StunConfig) -> Result<Self, WebrtcConsumerError> {
            let pipeline = gst::Pipeline::with_name("webrtc_preview");
            let appsrc = make("appsrc", WEBRTC_ELEMENT_NAMES[0])?
                .dynamic_cast::<gst_app::AppSrc>()
                .map_err(|_| WebrtcConsumerError::Gst("appsrc cast".to_string()))?;
            appsrc.set_caps(Some(
                &gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            ));
            appsrc.set_format(gst::Format::Time);
            appsrc.set_is_live(true);
            appsrc.set_property("do-timestamp", true);

            let inparse = make("h264parse", WEBRTC_ELEMENT_NAMES[1])?;
            let pay = make("rtph264pay", WEBRTC_ELEMENT_NAMES[2])?;
            pay.set_property_from_str("config-interval", "-1");
            pay.set_property("pt", 96u32);
            let rtpcaps = make("capsfilter", "webrtc_rtpcaps")?;
            rtpcaps.set_property(
                "caps",
                gst::Caps::builder("application/x-rtp")
                    .field("media", "video")
                    .field("encoding-name", "H264")
                    .field("payload", 96i32)
                    .field("clock-rate", 90000i32)
                    .build(),
            );
            let webrtcbin = make("webrtcbin", WEBRTC_ELEMENT_NAMES[3])?;
            webrtcbin.set_property_from_str("bundle-policy", "max-bundle");
            if let Some(uri) = stun.server_uri() {
                webrtcbin.set_property("stun-server", uri);
            }

            let elements = [
                appsrc.upcast_ref::<gst::Element>(),
                &inparse,
                &pay,
                &rtpcaps,
                &webrtcbin,
            ];
            pipeline
                .add_many(elements)
                .map_err(|e| WebrtcConsumerError::Gst(format!("add: {e}")))?;
            gst::Element::link_many([
                appsrc.upcast_ref::<gst::Element>(),
                &inparse,
                &pay,
                &rtpcaps,
                &webrtcbin,
            ])
            .map_err(|e| WebrtcConsumerError::Gst(format!("link: {e}")))?;

            pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| WebrtcConsumerError::Gst(format!("set PLAYING: {e}")))?;

            Ok(Self {
                pipeline,
                appsrc,
                webrtcbin,
            })
        }

        /// The `webrtcbin` element, for connecting `on-negotiation-needed` /
        /// `on-ice-candidate` and reading state.
        #[must_use]
        pub fn webrtcbin(&self) -> &gst::Element {
            &self.webrtcbin
        }

        /// The consumer's sub-pipeline, for introspecting the attached graph
        /// (e.g. asserting every `webrtcbin` element is present, then gone).
        #[must_use]
        pub fn pipeline(&self) -> &gst::Pipeline {
            &self.pipeline
        }

        /// Push one shared-leg access unit into the sender's `appsrc`.
        ///
        /// # Errors
        /// [`WebrtcConsumerError::Gst`] if the push fails (e.g. pipeline flushing).
        pub fn push_au(&self, au: &AccessUnit) -> Result<(), WebrtcConsumerError> {
            let buffer = gst::Buffer::from_slice(au.data.clone());
            self.appsrc
                .push_buffer(buffer)
                .map(|_| ())
                .map_err(|e| WebrtcConsumerError::Gst(format!("push_buffer: {e:?}")))
        }

        /// Apply the browser's answer SDP to `webrtcbin` (`set-remote-description`).
        ///
        /// # Errors
        /// [`WebrtcConsumerError::Gst`] if the SDP cannot be parsed.
        pub fn set_remote_answer(&self, sdp: &str) -> Result<(), WebrtcConsumerError> {
            let msg = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
                .map_err(|e| WebrtcConsumerError::Gst(format!("parse answer sdp: {e}")))?;
            let answer =
                gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, msg);
            self.webrtcbin
                .emit_by_name::<()>("set-remote-description", &[&answer, &None::<gst::Promise>]);
            Ok(())
        }

        /// Add a browser-trickled ICE candidate to `webrtcbin`.
        pub fn add_remote_candidate(&self, candidate: &IceCandidate) {
            self.webrtcbin.emit_by_name::<()>(
                "add-ice-candidate",
                &[&candidate.sdp_m_line_index, &candidate.candidate],
            );
        }

        /// Bring the sub-pipeline to `Null`, removing every `webrtcbin` element
        /// from the running graph and releasing all WebRTC resources.
        pub fn detach(self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    impl Drop for WebrtcConsumer {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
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
    fn stun_defaults_to_public_server_and_turn_is_absent() {
        let cfg = StunConfig::default();
        assert_eq!(cfg.server_uri(), Some(DEFAULT_STUN_SERVER));
        assert!(DEFAULT_STUN_SERVER.starts_with("stun://"));
        // disabled() is the host-candidate-only path the ICE-fail test uses.
        assert_eq!(StunConfig::disabled().server_uri(), None);
        assert_eq!(
            StunConfig::new("stun://t:1").server_uri(),
            Some("stun://t:1")
        );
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

    #[test]
    fn failure_reason_strings_are_stable() {
        assert_eq!(PreviewFailureReason::IceFailed.as_str(), "ice_failed");
        assert_eq!(PreviewFailureReason::IceTimeout.as_str(), "ice_timeout");
    }
}
