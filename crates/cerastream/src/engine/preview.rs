//! Preview control facade extracted onto the engine (E5, no behavior change).
//!
//! Holds the [`Engine`] preview control methods the IPC facade delegates to —
//! the on-demand WebRTC remote sessions and the preview-availability/publisher
//! wiring — plus the two small remote-session helpers they use. The shared
//! session/idle director lives in [`super::preview_leg`] and the appsink
//! publishers in [`super::preview_publish`].

use std::sync::Arc;

use tokio::sync::broadcast;

use cerastream_core::preview::{
    IceCandidate, LegControl, PreviewEvent, RemoteSessionError, RemoteSessionEvent, SignalingInput,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{
    PreviewAvailability, PreviewSessionResult, PreviewTier, PreviewTransport,
};

use super::preview_publish::build_idle_preview_pipeline;
use super::Engine;

/// Map a typed remote-session error onto the IPC Tier-1 surface. The frozen
/// eight-member `RpcErrorCode` enum has no limit/session code, so the typed
/// `RejectedLimit` is carried as an internal error whose message is machine-stable
/// (`preview.rejected_limit:`); the authoritative typed value stays in
/// `cerastream-core` (ADR-0002 keeps the application enum frozen within the major).
fn map_remote_error(err: RemoteSessionError) -> EngineError {
    match err {
        RemoteSessionError::RejectedLimit { max } => EngineError::Internal(format!(
            "preview.rejected_limit: remote preview session limit reached (max {max})"
        )),
        RemoteSessionError::UnknownSession(id) => {
            EngineError::Internal(format!("preview.unknown_session: {id}"))
        }
        RemoteSessionError::Signaling(e) => {
            EngineError::Internal(format!("preview.signaling: {e}"))
        }
    }
}

/// Parse a browser `RTCIceCandidateInit` (`{ candidate, sdpMLineIndex }`) carried
/// in `preview-session` `signal`. Returns `None` for an absent/empty candidate.
fn parse_ice_candidate(ice: &serde_json::Value) -> Option<IceCandidate> {
    let candidate = ice.get("candidate")?.as_str()?;
    if candidate.is_empty() {
        return None;
    }
    let m_line = ice
        .get("sdpMLineIndex")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32;
    Some(IceCandidate::new(m_line, candidate))
}

// === IMPL ENGINE (methods) ===
impl Engine {
    /// Record the local preview WebSocket bind outcome so `get-capabilities`
    /// reports it (Todo 13). Called once by `run.rs`; a failed/absent bind still
    /// reports `bound: false` (never blocks `READY=1`).
    pub fn set_preview_availability(&self, availability: PreviewAvailability) {
        let _ = self.preview_availability.set(availability);
    }

    /// The shared preview-leg activation handle handed to the preview server as its
    /// `LegControl` (Todo 14). The server toggles it on the first/last consumer;
    /// the engine installs the live leg into the same handle at `build_session`.
    #[must_use]
    pub fn preview_leg_control(&self) -> Arc<dyn LegControl> {
        Arc::new(super::retirement::SessionPreviewControl {
            inner: Arc::clone(&self.inner),
            preview: Arc::clone(&self.preview_leg),
        })
    }

    /// Attach the preview server's access-unit publisher (Todo 14). Once set,
    /// `build_session` splices the fixed-H.264 preview leg and pumps its appsink
    /// onto this bus; unset (no server) leaves the session preview-free.
    ///
    /// The same publisher also feeds the standalone idle-preview pipeline (Todo
    /// 58): wiring it here installs the idle-pipeline builder into the director,
    /// capturing the device registry + platform so a preview client connecting to
    /// an idle engine gets a fresh capture→encode pipeline off the same device.
    ///
    /// The builder reads the configured capture geometry on EVERY build, not once
    /// here, so a preview opened after a `start` or a `change-config` picks up the
    /// new geometry without the publisher being re-wired.
    pub fn set_preview_publisher(&self, publisher: broadcast::Sender<PreviewEvent>) {
        let registry = Arc::clone(&self.device_registry);
        let geometry = self.preview_leg.capture_geometry();
        let plan = self.plan;
        let builder_publisher = publisher.clone();
        self.preview_leg.set_idle_builder(Box::new(move |input_id| {
            let (capture, program) = geometry.snapshot();
            build_idle_preview_pipeline(
                &registry,
                plan,
                &builder_publisher,
                input_id,
                &capture,
                program,
            )
        }));
        let _ = self.preview_publisher.set(publisher);
    }

    pub(crate) fn preview_start(
        &self,
        tier: PreviewTier,
    ) -> Result<PreviewSessionResult, EngineError> {
        match tier {
            PreviewTier::Webrtc => {
                let session_id = {
                    let mut mgr = self.remote_preview.lock();
                    mgr.open(self.stun.clone(), self.now_ms())
                        .map_err(map_remote_error)?
                };
                self.publish_preview(&session_id, "starting");
                Ok(PreviewSessionResult {
                    session_id,
                    tier: PreviewTier::Webrtc,
                    transport: PreviewTransport::Webrtc { sdp: None },
                })
            }
            PreviewTier::Webcodecs => Err(EngineError::PreviewUnsupportedTier(
                "WebCodecs preview uses CeraUI's /preview WebSocket, not the control socket"
                    .to_string(),
            )),
        }
    }

    pub(crate) fn preview_signal(
        &self,
        session_id: String,
        sdp: Option<String>,
        ice: Option<serde_json::Value>,
    ) -> Result<PreviewSessionResult, EngineError> {
        {
            let mut mgr = self.remote_preview.lock();
            if let Some(sdp) = sdp {
                mgr.signal(&session_id, SignalingInput::RemoteAnswer(sdp))
                    .map_err(map_remote_error)?;
            }
            if let Some(candidate) = ice.as_ref().and_then(parse_ice_candidate) {
                mgr.signal(&session_id, SignalingInput::RemoteCandidate(candidate))
                    .map_err(map_remote_error)?;
            }
        }
        Ok(PreviewSessionResult {
            session_id,
            tier: PreviewTier::Webrtc,
            transport: PreviewTransport::Webrtc { sdp: None },
        })
    }

    pub(crate) fn preview_stop(
        &self,
        session_id: String,
    ) -> Result<PreviewSessionResult, EngineError> {
        let was_live = {
            let mut mgr = self.remote_preview.lock();
            let known = mgr.signal(&session_id, SignalingInput::Close).is_ok();
            mgr.close(&session_id);
            known
        };
        // Only sessions that were actually alive get a "stopped" event — a stale
        // id (already failed/timed out) already had its terminal event published.
        if was_live {
            self.publish_preview(&session_id, "stopped");
        }
        Ok(PreviewSessionResult {
            session_id,
            tier: PreviewTier::Webrtc,
            transport: PreviewTransport::Webrtc { sdp: None },
        })
    }

    fn publish_preview(&self, session_id: &str, phase: &str) {
        self.publish(Event::Preview {
            seq: 0,
            session_id: session_id.to_string(),
            phase: phase.to_string(),
        });
    }

    /// Sweep remote-preview ICE deadlines: any session that has not reached
    /// connected within the 30 s budget is failed with a typed
    /// `PreviewSessionFailed`, its `webrtcbin` resources released, and its slot
    /// freed. Driven from the `run` supervision loop (no extra thread).
    pub fn sweep_preview_timeouts(&self) {
        let failed: Vec<RemoteSessionEvent> = {
            let mut mgr = self.remote_preview.lock();
            let events = mgr.poll_ice_timeouts(self.now_ms());
            for event in &events {
                if let RemoteSessionEvent::Failed { session_id, .. } = event {
                    mgr.close(session_id);
                }
            }
            events
        };
        for event in failed {
            self.publish_preview(event.session_id(), event.phase());
        }
    }
}

#[cfg(test)]
mod tests {
    use cerastream_core::preview::RemoteSessionError;

    use super::*;

    #[test]
    fn malformed_or_empty_ice_candidates_are_ignored() {
        let fixtures = [
            serde_json::json!({}),
            serde_json::json!({ "candidate": 7 }),
            serde_json::json!({ "candidate": "" }),
        ];

        assert!(fixtures
            .iter()
            .all(|ice| parse_ice_candidate(ice).is_none()));
    }

    #[test]
    fn an_ice_candidate_without_a_media_line_defaults_to_zero() {
        let ice = serde_json::json!({ "candidate": "candidate:1" });

        let candidate = parse_ice_candidate(&ice).expect("valid candidate");
        assert_eq!(candidate.sdp_m_line_index, 0);
        assert_eq!(candidate.candidate, "candidate:1");
    }

    #[test]
    fn an_explicit_ice_media_line_is_preserved() {
        let ice = serde_json::json!({
            "candidate": "candidate:2",
            "sdpMLineIndex": 3
        });

        let candidate = parse_ice_candidate(&ice).expect("valid candidate");
        assert_eq!(candidate.sdp_m_line_index, 3);
    }

    #[test]
    fn remote_session_lookup_failures_keep_their_machine_prefixes() {
        let limit = map_remote_error(RemoteSessionError::RejectedLimit { max: 2 });
        let unknown = map_remote_error(RemoteSessionError::UnknownSession("missing".to_string()));

        assert!(limit.to_string().contains("preview.rejected_limit:"));
        assert!(unknown.to_string().contains("preview.unknown_session:"));
    }
}
