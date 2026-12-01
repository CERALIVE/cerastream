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
//! answers, and ICE candidates trickle both ways over the preview WebSocket
//! (ADR-0006 §2 — the active signaling transport; the JSON-RPC `preview-session`
//! scaffolding is retained frozen but superseded). This module owns:
//!   * [`StunConfig`] — host-only ICE by default (**no STUN, no TURN**; ADR-0006
//!     §5), overridable to an explicit STUN URI via config but never shipped on.
//!   * [`SignalingMachine`] — the offer/answer + ICE protocol state machine (pure).
//!   * [`RemoteSessionManager`] — the on-demand session registry with the
//!     concurrent-session **cap** (a 3rd session is a typed
//!     [`RemoteSessionError::RejectedLimit`]).
//!   * the ICE-failure deadline ([`ICE_FAILURE_TIMEOUT_MS`]) that turns an
//!     unreachable peer into a typed [`RemoteSessionEvent::Failed`]
//!     (`PreviewSessionFailed`) within 30 s.
//!
//! The live `webrtcbin` element wiring lives in the `gst`/`webrtc`-gated
//! submodule (`WebrtcConsumer`); everything above is pure and unit-tested with
//! no GStreamer present.
//!
//! Layout:
//!   * `ice` — [`StunConfig`], [`IceCandidate`], and the gated `WebrtcConsumer`.
//!   * `signaling` — the [`SignalingMachine`] FSM + its typed events/errors.
//!   * `session` — the [`RemoteSessionManager`] cap + ICE-deadline registry.

#[cfg(feature = "webrtc")]
mod apply;
mod ice;
mod session;
mod signaling;
#[cfg(feature = "webrtc")]
pub(crate) mod ws;

pub use ice::{IceCandidate, StunConfig};

/// The typed `webrtc-failed` frame, the client's ladder-descent trigger.
///
/// Built here rather than in the `webrtc`-gated signaling driver because a build
/// WITHOUT that feature must still be able to say so — silence on the socket is
/// indistinguishable from a dropped connection and puts the client in an endless
/// reconnect instead of one rung down.
pub(crate) fn failed_frame(session_id: Option<&str>, reason: PreviewFailureReason) -> String {
    serde_json::json!({
        "type": "webrtc-failed",
        "session_id": session_id,
        "reason": reason.as_str(),
    })
    .to_string()
}
pub use session::{
    RemoteSessionError, RemoteSessionManager, DEFAULT_MAX_REMOTE_SESSIONS, ICE_FAILURE_TIMEOUT_MS,
};
pub use signaling::{
    PreviewFailureReason, RemoteSessionEvent, SignalingAction, SignalingError, SignalingInput,
    SignalingMachine, SignalingState,
};

#[cfg(feature = "webrtc")]
pub use apply::{OfferFailure, QUARANTINE_LIMIT};
#[cfg(feature = "webrtc")]
pub use ice::{IceConnState, WebrtcConsumer, WebrtcConsumerError, WEBRTC_ELEMENT_NAMES};
