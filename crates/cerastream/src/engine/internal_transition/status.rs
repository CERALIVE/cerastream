//! Wire status and terminal notice for one internal capture transaction.

use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{
    CaptureState, CaptureStatus, CaptureTransition, Event, FailoverRatePolicy, TransitionKind,
};
use cerastream_ipc::messages::StreamState;

use super::super::Engine;

/// The transition frame uses the outgoing session's real encode report, never
/// fabricated codec or geometry. A standby-only session may have no capture
/// block yet; the transition is still expressed in the optional capture block.
pub(super) fn transition_status_event(
    engine: &Engine,
    kind: TransitionKind,
    since_ms: u64,
) -> Option<Event> {
    let (mut active_encode, attempt_id) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref()?;
        (session.active_encode(), inner.attempt_id())
    };
    let mut capture = active_encode.capture.take().unwrap_or(CaptureStatus {
        state: CaptureState::Normal,
        live_inputs: Vec::new(),
        degraded_inputs: Vec::new(),
        standby_since_ms: None,
        suspension: None,
        transition: None,
        active_source: None,
        retime: None,
        failover_rate_policy: FailoverRatePolicy::Retime,
    });
    capture.transition = Some(CaptureTransition { kind, since_ms });
    active_encode.capture = Some(capture);
    Some(Event::Status {
        seq: 0,
        state: StreamState::Streaming,
        streaming: true,
        snapshot: false,
        attempt_id,
        active_input: active_encode.active_input.clone(),
        active_profile: None,
        buffering: None,
        spooled_bytes: None,
        data_headroom_bytes: None,
        disk_warning: None,
        active_encode: Some(Box::new(active_encode)),
        preview_encoder_realized: None,
        session_audio: Default::default(),
    })
}

pub(super) fn internal_transition_failed_error(reason: &str) -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some(format!("internal capture transition failed: {reason}")),
        selected: false,
        capture_cause: None,
    }
}

/// `stop_locked` returns early when the session is already absent; terminal
/// internal paths must restore the persisted backend and publish Idle themselves.
pub(super) fn publish_idle_and_restore(engine: &Engine) {
    if let Err(error) = engine.restore_persisted_audio_backend() {
        cerastream_core::jlog!(
            Error,
            "audio backend restore after internal transition: {error}"
        );
    }
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Idle;
        inner.current_params = None;
        inner.transition_cancel = None;
        inner.intent.projection_diverged = false;
        inner.finish_attempt();
        engine.publish_lifecycle(Event::status(StreamState::Idle, false, None));
    }
}
