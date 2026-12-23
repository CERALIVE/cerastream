//! Opt-in adaptation of an automatically selected, slower capture backup.
//! The operator's intent is never rewritten; only an internal session projection
//! changes, and a stable return requests the full original intent.

use std::time::{Duration, Instant};

use cerastream_core::graph::config_mapping::framerate_to_wire;
use cerastream_core::sources::{stable_identity, DeviceKind, DiscoveredDevice};
use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{Event, FailoverRatePolicy, SuspensionKind, TransitionKind};
use cerastream_ipc::messages::{StartParams, StreamState};

use super::capture::source_mode::{SourceMode, SourceModeClass};
use super::capture::{self, orientation, CaptureLegBuild, CaptureLegTarget};
use super::capture_resilience::{ActiveIntent, OwnedCaptureLegBuild};
use super::passthrough_suspend::{MAX_RESUME_ATTEMPTS, RESUME_STABLE_DWELL_MS};
use super::session::resolve_overrides;
use super::{Engine, Inner, Session, SessionMode};

pub(super) const ADAPT_DWELL_MS: u64 = 5_000;

/// Keep the original open's identity across the rebuild, even without an
/// orientation preference. A node number alone cannot override a known key.
pub(super) struct Primary {
    pub(super) route: ActiveIntent,
    key: Option<String>,
}

impl Primary {
    pub(super) fn matches(&self, device: &DiscoveredDevice) -> bool {
        // A rebuild while already missing can carry just the stable route.
        if self.key.is_none() && self.route.stable_id.is_some() {
            return self.route.stable_id == stable_identity(device);
        }
        self.key == orientation::identity(device)
            && (self.key.is_some() || self.route.id == device.id)
    }

    // Only the source gets the primary request. The switch still requires
    // the adapted graph's output caps until Restore wins its dwell.
    pub(super) fn source(
        &self,
        device: &DiscoveredDevice,
        build: CaptureLegBuild<'_>,
        intended: &StartParams,
    ) -> Option<OwnedCaptureLegBuild> {
        if !self.matches(device) || orientation::bound(build.overrides, device).is_some() {
            return None;
        }
        let overrides = resolve_overrides(intended).ok()?;
        Some(OwnedCaptureLegBuild::from_build(&CaptureLegBuild {
            overrides: &overrides,
            selected: Some(&device.id),
            intent: capture::capture_intent_from_pipeline(&intended.pipeline).ok()?,
            input_mode: capture::requested_capture_mode(intended.input_mode).ok()?,
            ..build
        }))
    }
}

impl Inner {
    pub(super) fn primary_during_rebuild(
        &self,
        picked: Option<&str>,
        device: &DiscoveredDevice,
        build: CaptureLegBuild<'_>,
    ) -> Option<OwnedCaptureLegBuild> {
        let backup = self.rate_adapt_projection.as_ref()?.input_id.as_deref()?;
        if picked != Some(backup) || backup == device.id {
            return None;
        }
        self.rate_adapt_origin
            .as_ref()?
            .source(device, build, self.intent.intended.as_ref()?)
    }

    pub(super) fn follow_primary(&mut self, route: &str, device: &DiscoveredDevice) {
        let Some(primary) = self.rate_adapt_origin.as_mut() else {
            return;
        };
        if primary.route.id != route || route == device.id || !primary.matches(device) {
            return;
        }
        primary.route.id.clone_from(&device.id);
        self.intent.suspended_input_id = Some(device.id.clone());
        if let Some(params) = &mut self.intent.intended {
            if params.input_id.as_deref() == Some(route) {
                params.input_id = Some(device.id.clone());
            }
        }
    }
}

/// Set only by the successful automatic active-pad actuator, never by the
/// operator's `switch-input` path. It is session-scoped and cannot outlive a rebuild.
#[derive(Clone)]
pub(super) struct AutomaticFailover {
    pub(super) input_id: String,
    pub(super) since: Instant,
}

/// A changed active pad (even to the same id) or changed source-mode class starts
/// a new continuous dwell. The actuator's time, not the first supervision poll,
/// anchors an uninterrupted mode.
pub(super) struct AdaptDwell {
    input_id: String,
    automatic_since: Instant,
    class: SourceModeClass,
    since: Instant,
}

pub(super) fn capture_loss_observed(engine: &Engine, session: &Session, id: &str) -> bool {
    let Some(ctx) = session.rebind.as_ref() else {
        return true;
    };
    if session.degraded_inputs.iter().any(|lost| lost == id) || !ctx.committed_at.contains_key(id) {
        return true;
    }
    // ALSA discovery can hold this mutex across a native probe. Contention
    // is not evidence of capture loss.
    let Ok(discovery) = engine.device_registry.try_lock() else {
        return false;
    };
    match discovery.get(id) {
        Some(row) => {
            row.kind != DeviceKind::Video
                || ctx
                    .capture_keys
                    .get(id)
                    .is_some_and(|key| *key != orientation::identity(row))
        }
        // A live libuvc leg hides its own V4L2 node.
        None => session
            .legs
            .iter()
            .find(|leg| leg.is_capture && leg.id == id)
            .is_some_and(|leg| leg.held_device.is_none()),
    }
}

impl Engine {
    pub(crate) fn rate_adapt_tick(&self) {
        self.rate_adapt_tick_at(Instant::now());
    }

    pub(super) fn rate_adapt_tick_at(&self, now: Instant) {
        let mut inner = self.inner.lock();
        let notice = rate_adapt_tick_locked(self, &mut inner, now);
        drop(inner);
        if let Some(notice) = notice {
            self.publish(notice);
        }
    }
}

fn rate_adapt_tick_locked(engine: &Engine, inner: &mut Inner, now: Instant) -> Option<Event> {
    if inner.failover_rate_policy != FailoverRatePolicy::Adapt {
        inner.rate_adapt_dwell = None;
        return None;
    }
    if inner.state != StreamState::Streaming
        || inner.change_in_flight
        || inner.intent.pending.is_some()
        || inner.transition_scheduled
    {
        return None;
    }
    let session = inner.session.as_ref()?;
    if session.mode != SessionMode::Transcode || session.composition.is_some() {
        return None;
    }
    match inner.intent.suspension {
        Some(suspension) if suspension.suspension_kind == SuspensionKind::RateAdapted => {
            inner.rate_adapt_dwell = None;
            match suspension.kind {
                TransitionKind::SafeHarbor if inner.rate_adapt_restore_pending => {
                    inner.intent.resume_attempts += 1;
                    let exhausted = inner.intent.resume_attempts == MAX_RESUME_ATTEMPTS;
                    inner.rate_adapt_restore_pending = false;
                    if let Some(projection) = inner
                        .rate_adapt_projection
                        .clone()
                        .filter(|_| !inner.operator_stop_matched())
                    {
                        inner
                            .intent
                            .set_pending_backup_recovery(projection, inner.counter);
                    }
                    exhausted.then_some(Event::Error {
                        seq: 0,
                        code: ProcessErrorCode::CaptureVideoError,
                        source: ProcessErrorSource::Engine,
                        reason: Some(
                            "failover mode restore failed; streaming the backup camera".into(),
                        ),
                        selected: false,
                        capture_cause: None,
                    })
                }
                TransitionKind::Adapt => {
                    if inner.intent.resume_attempts >= MAX_RESUME_ATTEMPTS {
                        return None;
                    }
                    let intended = inner.intent.intended.as_ref()?;
                    let ctx = session.rebind.as_ref()?;
                    let id = match &inner.rate_adapt_origin {
                        Some(primary) => {
                            let id = &primary.route.id;
                            if ctx.identities.get(id) != Some(&primary.route.stable_id)
                                || primary.key.is_some()
                                    && ctx.capture_keys.get(id) != Some(&primary.key)
                            {
                                return None;
                            }
                            id
                        }
                        None => intended
                            .input_id
                            .as_ref()
                            .or(inner.intent.suspended_input_id.as_ref())?,
                    };
                    let committed = ctx.committed_at.get(id)?;
                    if now.saturating_duration_since(*committed)
                        >= Duration::from_millis(RESUME_STABLE_DWELL_MS)
                        && !inner.operator_stop_matched()
                        && !capture_loss_observed(engine, session, id)
                    {
                        inner.rate_adapt_restore_pending = true;
                        let mut primary = intended.clone();
                        primary.input_id = Some(id.clone());
                        inner
                            .intent
                            .set_pending_rate_restore(primary, inner.counter, id.clone());
                    }
                    None
                }
                TransitionKind::SafeHarbor
                | TransitionKind::Suspend
                | TransitionKind::Resume
                | TransitionKind::Restore => None,
            }
        }
        Some(_) => None,
        None => {
            inner.rate_adapt_restore_pending = false;
            inner.rate_adapt_projection = None;
            inner.rate_adapt_origin = None;
            let Some(failover) = session.automatic_failover.as_ref() else {
                inner.rate_adapt_dwell = None;
                return None;
            };
            let Some(ctx) = session.rebind.as_ref() else {
                inner.rate_adapt_dwell = None;
                return None;
            };
            if failover.input_id != session.active
                || ctx
                    .operator_active
                    .as_ref()
                    .is_none_or(|intent| intent.id == session.active)
            {
                inner.rate_adapt_dwell = None;
                return None;
            }
            let Some(mode) = session
                .legs
                .iter()
                .find(|leg| leg.id == session.active)
                .and_then(|leg| leg.source_mode)
                .filter(|mode| {
                    matches!(
                        mode.class,
                        SourceModeClass::Retimed
                            | SourceModeClass::Rescaled
                            | SourceModeClass::RetimedRescaled
                    )
                })
            else {
                inner.rate_adapt_dwell = None;
                return None;
            };
            let intended = inner.intent.intended.as_ref()?;
            let Some(projection) = backup_projection(intended, &session.active, mode) else {
                inner.rate_adapt_dwell = None;
                return None;
            };
            let dwell = inner.rate_adapt_dwell.get_or_insert_with(|| AdaptDwell {
                input_id: session.active.clone(),
                automatic_since: failover.since,
                class: mode.class,
                since: failover.since,
            });
            if dwell.input_id != session.active
                || dwell.automatic_since != failover.since
                || dwell.class != mode.class
            {
                *dwell = AdaptDwell {
                    input_id: session.active.clone(),
                    automatic_since: failover.since,
                    class: mode.class,
                    since: if dwell.class == mode.class {
                        failover.since
                    } else {
                        now
                    },
                };
            }
            if now.saturating_duration_since(dwell.since) >= Duration::from_millis(ADAPT_DWELL_MS) {
                let route = ctx.operator_active.clone()?;
                let key = ctx.capture_keys.get(&route.id).cloned().flatten();
                inner.intent.suspended_input_id = Some(route.id.clone());
                inner.rate_adapt_origin = Some(Primary { route, key });
                inner.rate_adapt_projection = Some(projection.clone());
                Engine::request_internal_transition(inner, TransitionKind::Adapt, projection);
            }
            None
        }
    }
}

/// A physical unplug removes the intended device from the registry. An adapted
/// rebuild must carry its old identity into the new session's rejoin roster or
/// the returning camera will never be probed, so Restore can never fire.
pub(super) fn preserve_intended_route(inner: &Inner, session: &mut Session) {
    let (Some(projection), Some(origin)) = (
        inner.rate_adapt_projection.as_ref(),
        inner.rate_adapt_origin.as_ref(),
    ) else {
        return;
    };
    if projection.input_id.as_deref() != Some(&session.active) || origin.route.id == session.active
    {
        return;
    }
    preserve_route(&origin.route, session);
}

pub(super) fn preserve_route(
    origin: &super::capture_resilience::ActiveIntent,
    session: &mut Session,
) {
    let Some(ctx) = session.rebind.as_mut() else {
        return;
    };
    if ctx.builds.contains_key(&origin.id) {
        // A rebuild may itself have reopened the primary before the next tick.
        if session
            .legs
            .iter()
            .any(|leg| leg.is_capture && leg.id == origin.id)
        {
            ctx.committed_at
                .entry(origin.id.clone())
                .or_insert_with(Instant::now);
        }
        return;
    }
    let Some(build) = ctx.builds.get(&session.active).cloned() else {
        return;
    };
    let Some(switch) = session.switch.as_ref() else {
        return;
    };
    ctx.builds.insert(origin.id.clone(), build);
    ctx.identities
        .insert(origin.id.clone(), origin.stable_id.clone());
    session
        .capture_targets
        .insert(origin.id.clone(), CaptureLegTarget::Switch(switch.clone()));
    session.degraded_inputs.push(origin.id.clone());
}

fn backup_projection(
    intended: &StartParams,
    backup_id: &str,
    mode: SourceMode,
) -> Option<StartParams> {
    let overrides = resolve_overrides(intended).ok()?;
    let requested = overrides.resolution?.dims();
    let actual = mode.resolution.dims();
    if actual.0 > requested.0
        || actual.1 > requested.1
        || framerate_to_wire(mode.framerate) > framerate_to_wire(overrides.framerate?)
    {
        return None;
    }
    let mut projection = intended.clone();
    if actual != requested {
        super::output_size::limit_to_backup(&mut projection, mode.resolution).ok()?;
    }
    projection.input_id = Some(backup_id.to_string());
    if projection.orientation_owner.is_some() {
        projection.input_mode = None;
    }
    projection.resolution = Some(format!("{}x{}", actual.0, actual.1));
    projection.framerate = Some(framerate_to_wire(mode.framerate));
    Some(projection)
}

#[cfg(test)]
mod picture_shape_tests {
    use super::*;
    use crate::engine::intent::{project, suspension_after_success};
    use crate::engine::session::resolve_session_encode;
    use cerastream_core::graph::{Framerate, Resolution};
    use cerastream_hal::HardwareKind;

    fn output(params: &StartParams) -> (u32, u32) {
        resolve_session_encode(HardwareKind::Generic, params)
            .unwrap()
            .output
            .size
    }
    fn original(shape: &str, size: &str) -> StartParams {
        serde_json::from_value(serde_json::json!({
            "pipeline":"libuvch264","input_id":"front","picture_shape":shape,"locked_size":size,
            "resolution":"1920x1080","framerate":30,"failover_rate_policy":"adapt",
            "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
            "bitrate":{"min_bitrate":500,"max_bitrate":3000}
        }))
        .unwrap()
    }
    #[test]
    fn backup_only_refits_the_projection_and_restore_uses_the_original_lock() {
        for (shape, size, before, adapted) in [
            ("vertical", "1080x1920", (1080, 1920), (720, 1280)),
            ("match-feed", "1440x1080", (1440, 1080), (960, 720)),
            // The 720p backup is smaller than the 1080p capture preset,
            // but still larger than the restored program.
            ("vertical", "480x852", (480, 852), (480, 852)),
            ("match-feed", "640x480", (640, 480), (640, 480)),
        ] {
            let params = original(shape, size);
            assert_eq!(output(&params), before);
            let backup = backup_projection(
                &params,
                "rear",
                SourceMode {
                    resolution: Resolution::P720,
                    framerate: Framerate::F30,
                    class: SourceModeClass::Rescaled,
                },
            )
            .unwrap();
            assert_eq!(output(&backup), adapted);
            assert_eq!(params.locked_size.as_deref(), Some(size));
            let mut intent = super::super::intent::IntentState::default();
            intent.on_operator_start(params.clone());
            intent.suspension = suspension_after_success(TransitionKind::Adapt, 0, Some(&params));
            assert_eq!(output(&intent.merge_base(&backup)), before);
        }
    }
    #[test]
    fn safe_harbor_suspend_resume_and_profile_restore_keep_the_same_pixels() {
        let mut params = original("match-feed", "1080x1440");
        params.resolution = None;
        assert_eq!(output(&params), (1080, 1440));
        for kind in [
            TransitionKind::SafeHarbor,
            TransitionKind::Suspend,
            TransitionKind::Resume,
            TransitionKind::Restore,
        ] {
            let next = project(
                &params,
                suspension_after_success(kind, 0, Some(&params)),
                Some(Resolution::P720),
            );
            assert_eq!(output(&next), (1080, 1440), "{kind:?}");
        }
        params.pipeline = "test".into();
        assert_eq!(output(&params), (1080, 1440));
    }
}
