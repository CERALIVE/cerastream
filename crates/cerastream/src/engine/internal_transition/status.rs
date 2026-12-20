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
        network_auto_resume: None,
        suspension: None,
        transition: None,
        active_source: None,
        retime: None,
        failover_rate_policy: FailoverRatePolicy::Retime,
    });
    capture.transition = Some(CaptureTransition { kind, since_ms });
    active_encode.capture = Some(capture);
    Some(Event::Status {
        stream_id: None,
        vacant: None,
        capture_transition_active: None,
        stop_cause: None,
        last_end: None,
        seq: 0,
        state: StreamState::Streaming,
        streaming: true,
        snapshot: false,
        attempt_id,
        stop_settlement: None,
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

pub(super) fn publish_terminal_idle(engine: &Engine) {
    let mut inner = engine.inner.lock();
    inner.current_params = None;
    inner.intent.projection_diverged = false;
    // An accepted Stop's identity, now in its slot, stays Stopping until released.
    engine.publish_terminal(&mut inner);
}
