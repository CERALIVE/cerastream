//! Passthrough source loss replaces the single-source graph with a transcode
//! session; its ordinary capture rebind then establishes the stable-return signal.

use std::time::{Duration, Instant};

use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_ipc::error::{CaptureCause, EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{Event, SuspensionKind, TransitionKind};
use cerastream_ipc::messages::{StartParams, StreamState, VideoPassthrough};

use super::held_devices::{attachment_moved, camera_unavailable, Rebuild};
use super::{Engine, Inner, Session, SessionMode};

pub(super) const RESUME_STABLE_DWELL_MS: u64 =
    super::capture_resilience::recovery_lanes::REPROMOTE_DWELL_MS;
pub(super) const MAX_RESUME_ATTEMPTS: u32 = 3;

/// The operator named the suspended primary, not just a node it used to own.
pub(super) struct NamedPrimary {
    pub(super) id: String,
    pub(super) unit: UsbAttachment,
}

pub(super) fn request_passthrough_suspend(inner: &mut Inner, input_id: &str) -> bool {
    if inner.intent.pending.is_some() || inner.change_in_flight {
        return false;
    }
    let Some(intended) = inner.recovery_params() else {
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
    let mut projection = without_passthrough(intended);
    projection.input_id = Some(input_id.to_string());
    Engine::request_internal_transition(inner, TransitionKind::Suspend, projection);
    true
}

fn without_passthrough(params: &StartParams) -> StartParams {
    StartParams {
        video_passthrough: Some(VideoPassthrough::Off),
        ..params.clone()
    }
}

impl Inner {
    /// Snapshot before the rebuild gives a renumbered pick its original name.
    pub(super) fn passthrough_return(&self) -> Option<(UsbAttachment, Instant)> {
        let pick = self.suspended_pick().filter(|pick| pick.is_back())?;
        let ctx = self.session.as_ref()?.rebind.as_ref()?;
        let since = *ctx.committed_at.get(pick.id())?;
        Some((pick.camera()?.usb_attachment.clone()?, since))
    }

    pub(super) fn restores_passthrough_cover(&self, proven: &StartParams) -> bool {
        self.suspended_pick().is_some() && proven.video_passthrough == Some(VideoPassthrough::Off)
    }

    pub(super) fn still_owes_passthrough(&mut self) -> bool {
        if self.suspended_pick().is_none() {
            return false;
        }
        // A queued Resume belongs to the retired graph. Let the new clock decide.
        let pending = self.intent.pending.as_ref();
        if pending.is_some_and(|r| r.kind == TransitionKind::Resume) {
            self.intent.pending = None;
        }
        !self.session.as_ref().is_some_and(Session::is_passthrough)
    }
}

impl Rebuild {
    /// The encoded shot can be the backup. Only the pick can earn the return.
    pub(super) fn join_passthrough_pick(&self, session: &mut Session) {
        let Some(pick) = session.cameras.pick() else {
            return;
        };
        let id = pick.id().to_owned();
        let back = pick.is_back();
        session.cameras.set_home(Some(&id));
        if !back {
            return;
        }
        let held = session
            .legs
            .iter()
            .find(|leg| leg.is_capture && leg.id == id)
            .and_then(|leg| leg.held_device.as_ref());
        let Some(camera) = held else {
            return;
        };
        let continued = self
            .passthrough_return
            .as_ref()
            .filter(|(unit, _)| camera.usb_attachment.as_ref() == Some(unit));
        if let Some(ctx) = session.rebind.as_mut() {
            let since = continued.map_or_else(Instant::now, |(_, since)| *since);
            ctx.committed_at.insert(id, since);
        }
    }
}

impl Engine {
    /// Builds `params`, or what [`Self::stand_in_for_rollback`] puts in their place.
    pub(super) fn build_or_replace<T>(
        &self,
        params: &mut StartParams,
        build: impl Fn(&StartParams) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let result = build(params);
        let Some(stand_in) = self.stand_in_for_rollback(params, result.as_ref().err()) else {
            return result;
        };
        *params = stand_in;
        build(params)
    }

    /// What a rollback runs once `failed` says the camera `params` need is gone: the stream
    /// the live loss of that camera falls back to, from which the same ticks resume `params`.
    /// Only passthrough and picture-in-picture need one. Any other stream stands by itself.
    /// A layout without its second camera runs its main one alone. If that is lost as well, the
    /// layout gets a last one: the stream the loss of its main camera falls back to.
    pub(super) fn stand_in_for_rollback(
        &self,
        params: &StartParams,
        failed: Option<&EngineError>,
    ) -> Option<StartParams> {
        let capture_causes = match failed? {
            EngineError::CaptureUnavailable { capture_causes, .. } => capture_causes.as_slice(),
            // The selected main camera can be absent before either probe runs.
            EngineError::DeviceNotFound(id)
                if params.composition.is_some() && params.input_id.as_ref() == Some(id) =>
            {
                &[]
            }
            _ => return None,
        };
        // Validation checks the inset first, so its absence says nothing about the primary.
        let missing_inset = params.composition.as_ref().is_some_and(|layout| {
            capture_causes
                .iter()
                .any(|entry| entry.device == layout.secondary_input_id)
        });
        // One that the replaced stream had open counts as there, so check its port too.
        let available = missing_inset.then(|| {
            let mut rows = self.build_cameras();
            rows.retain(|row| !attachment_moved(row));
            rows
        });
        let mut inner = self.inner.lock();
        let main_lost = inner
            .rebuild
            .main_alone
            .as_ref()
            .is_some_and(|main| capture_causes.iter().any(|entry| entry.device == *main));
        // Only layouts have a fixed sequence of stand-ins. Passthrough
        // keeps the same transcode projection if its backup also drops.
        let layout_stood_in = params.composition.is_some() && inner.rebuild.stood_in;
        if !inner.rebuild.restoring || layout_stood_in && !main_lost {
            return None;
        }
        let stand_in = if params.composition.is_some() {
            let primary = params
                .input_id
                .as_deref()
                .or_else(|| inner.rebuild.cameras.pick().map(|own| own.id()));
            // An open can fail before discovery removes the camera.
            let present = available.as_ref().and_then(|rows| {
                rows.iter().find(|row| {
                    Some(row.id.as_str()) == primary
                        && !capture_causes.iter().any(|entry| entry.device == row.id)
                })
            });
            if let Some(camera) = present {
                // Keep a switching graph so the inset can rejoin.
                let mut alone = without_passthrough(params);
                alone.composition = None;
                alone.input_id = Some(camera.id.clone());
                inner.rebuild.main_alone = Some(camera.id.clone());
                alone
            } else {
                inner.rebuild.main_alone = None;
                inner.rebuild.layout_primary.clone_from(&params.input_id);
                super::composition_suspend::suspend_to_secondary_projection(params)?
            }
        } else {
            (params.video_passthrough == Some(VideoPassthrough::On))
                .then(|| without_passthrough(params))?
        };
        inner.rebuild.stood_in = true;
        inner.rebuild.stands_in = true;
        inner.rebuild.suspends_passthrough = params.composition.is_none();
        Some(stand_in)
    }

    /// Refuses the start of a layout's main camera alone if that gives no picture, although it can still be
    /// plugged in and listed. Another camera would cover for it, and the stream would only wait for the main
    /// one. The next stand-in goes back to the second camera too.
    pub(super) fn refuse_lost_main(&self, session: &Session) -> Result<(), EngineError> {
        let main = self.inner.lock().rebuild.main_alone.clone();
        main.filter(|id| session.cameras.is_lost(id))
            .map_or(Ok(()), |id| {
                Err(camera_unavailable(
                    &id,
                    CaptureCause::NoSignal,
                    "gives no picture",
                ))
            })
    }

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

/// When the lost camera rejoined the stand-in stream, possibly on another port or under
/// another number.
pub(super) fn rejoined(session: &Session, input_id: &str) -> Option<Instant> {
    let ctx = session.rebind.as_ref()?;
    let id = session.cameras.home_id().unwrap_or(input_id);
    // One that lacks what is set would be refused, and the stream interrupted for nothing.
    let since = ctx.committed_at.get(id).copied();
    since.filter(|_| !session.cameras.stands_in(id))
}

fn passthrough_suspend_tick_locked(inner: &mut Inner, now: Instant) -> Option<Event> {
    if inner.state != StreamState::Streaming
        || inner.change_in_flight
        || inner.intent.pending.is_some()
        || inner.transition_scheduled
    {
        return None;
    }
    let session = inner.session.as_ref()?;
    if session.is_passthrough() && session.passthrough_lost {
        let id = session.active.clone();
        request_passthrough_suspend(inner, &id);
        return None;
    }
    let suspension = inner.intent.suspension?;
    if suspension.suspension_kind != SuspensionKind::PassthroughSourceAbsent {
        return None;
    }
    if session.mode != SessionMode::Transcode {
        return None;
    }
    // The ID that was picked, which the camera has again once passthrough resumes.
    let input_id = session
        .cameras
        .picked_name()
        .or_else(|| inner.recovery_params()?.input_id.as_deref())?
        .to_owned();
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
            let committed = rejoined(session, &input_id)?;
            if now.saturating_duration_since(committed)
                < Duration::from_millis(RESUME_STABLE_DWELL_MS)
            {
                return None;
            }
            let mut intended = inner.recovery_params()?.clone();
            intended.input_id = Some(input_id);
            Engine::request_internal_transition(inner, TransitionKind::Resume, intended);
            None
        }
        TransitionKind::Resume | TransitionKind::Adapt | TransitionKind::Restore => None,
    }
}
