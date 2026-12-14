//! Passthrough source loss replaces the single-source graph with a transcode
//! session; its ordinary capture rebind then establishes the stable-return signal.

use std::time::{Duration, Instant};

use cerastream_core::sources::DiscoveredDevice;
use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{Event, SuspensionKind, TransitionKind};
use cerastream_ipc::messages::{StreamState, VideoPassthrough};

use super::{Engine, Inner, Session, SessionMode};

pub(super) const RESUME_STABLE_DWELL_MS: u64 =
    super::capture_resilience::recovery_lanes::REPROMOTE_DWELL_MS;
pub(super) const MAX_RESUME_ATTEMPTS: u32 = 3;

pub(super) fn request_passthrough_suspend(inner: &mut Inner, input_id: &str) -> bool {
    if inner.intent.pending.is_some() || inner.change_in_flight {
        return false;
    }
    let Some(intended) = inner.intent.intended.as_ref() else {
        return false;
    };
    if intended
        .input_id
        .as_deref()
        .is_some_and(|id| id != input_id)
        || intended.video_passthrough == Some(VideoPassthrough::Off)
    {
        return false;
    }
    let mut projection = intended.clone();
    projection.input_id = Some(input_id.to_string());
    projection.video_passthrough = Some(VideoPassthrough::Off);
    inner.intent.suspended_input_id = Some(input_id.to_string());
    // A retry after a failed resume leaves the safe harbor, which has no camera.
    if let Some(camera) = inner
        .session
        .as_ref()
        .and_then(|session| session.passthrough_camera.clone())
    {
        inner.intent.suspended_camera = Some(camera);
    }
    Engine::request_internal_transition(inner, TransitionKind::Suspend, projection);
    true
}

impl Engine {
    pub(crate) fn passthrough_suspend_tick(&self) {
        self.passthrough_suspend_tick_at(Instant::now());
    }

    pub(super) fn passthrough_suspend_tick_at(&self, now: Instant) {
        let mut inner = self.inner.lock();
        let notice = passthrough_suspend_tick_locked(&mut inner, now);
        drop(inner);
        if let Some(notice) = notice {
            self.publish(notice);
        }
    }
}

/// When the lost camera rejoined the stand-in stream, and its record as it is now:
/// possibly on another port, or under another number, which the rejoin moved the
/// operator's pick to. The record keeps the ID that was picked.
fn rejoined(session: &Session, input_id: &str) -> Option<(Instant, Option<Box<DiscoveredDevice>>)> {
    let ctx = session.rebind.as_ref()?;
    let picked = ctx.operator_active.as_ref();
    let id = picked.map_or(input_id, |active| active.id.as_str());
    let committed = *ctx.committed_at.get(id)?;
    let leg = session.legs.iter().find(|leg| leg.id == id);
    let camera = leg.and_then(|leg| leg.held_device.clone()).map(|mut held| {
        held.id = input_id.to_string();
        held
    });
    Some((committed, camera))
}

fn passthrough_suspend_tick_locked(inner: &mut Inner, now: Instant) -> Option<Event> {
    if inner.state != StreamState::Streaming
        || inner.change_in_flight
        || inner.intent.pending.is_some()
        || inner.transition_scheduled
    {
        return None;
    }
    let suspension = inner.intent.suspension?;
    if suspension.suspension_kind != SuspensionKind::PassthroughSourceAbsent {
        return None;
    }
    let session = inner.session.as_ref()?;
    if session.mode != SessionMode::Transcode {
        return None;
    }
    let input_id = inner
        .intent
        .suspended_input_id
        .as_ref()
        .or_else(|| inner.intent.intended.as_ref()?.input_id.as_ref())?
        .clone();
    match suspension.kind {
        TransitionKind::SafeHarbor => {
            inner.intent.resume_attempts += 1;
            let exhausted = inner.intent.resume_attempts == MAX_RESUME_ATTEMPTS;
            request_passthrough_suspend(inner, &input_id);
            exhausted.then_some(Event::Error {
                seq: 0,
                code: ProcessErrorCode::CaptureVideoError,
                source: ProcessErrorSource::Engine,
                reason: Some("passthrough resume failed; streaming standby transcode".into()),
                selected: false,
                capture_cause: None,
            })
        }
        TransitionKind::Suspend => {
            if inner.intent.resume_attempts >= MAX_RESUME_ATTEMPTS {
                return None;
            }
            let (committed, camera) = rejoined(session, &input_id)?;
            if camera.is_some() {
                inner.intent.suspended_camera = camera;
            }
            if now.saturating_duration_since(committed)
                < Duration::from_millis(RESUME_STABLE_DWELL_MS)
            {
                return None;
            }
            let mut intended = inner.intent.intended.clone()?;
            intended.input_id = Some(input_id);
            Engine::request_internal_transition(inner, TransitionKind::Resume, intended);
            None
        }
        TransitionKind::Resume | TransitionKind::Adapt | TransitionKind::Restore => None,
    }
}
