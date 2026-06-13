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
//!
//! Layout:
//!   * [`ice`] — [`StunConfig`], [`IceCandidate`], and the gated [`WebrtcConsumer`].
//!   * [`signaling`] — the [`SignalingMachine`] FSM + its typed events/errors.
//!   * [`session`] — the [`RemoteSessionManager`] cap + ICE-deadline registry.

mod ice;
mod session;
mod signaling;

pub use ice::{IceCandidate, StunConfig, DEFAULT_STUN_SERVER};
pub use session::{
    RemoteSessionError, RemoteSessionManager, DEFAULT_MAX_REMOTE_SESSIONS, ICE_FAILURE_TIMEOUT_MS,
};
pub use signaling::{
    PreviewFailureReason, RemoteSessionEvent, SignalingAction, SignalingError, SignalingInput,
    SignalingMachine, SignalingState,
};

#[cfg(feature = "webrtc")]
pub use ice::{WebrtcConsumer, WebrtcConsumerError, WEBRTC_ELEMENT_NAMES};
