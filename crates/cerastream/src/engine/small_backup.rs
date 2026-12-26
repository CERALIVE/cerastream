//! A settings change of a live stream whose backup does not have the resolution that is set.
//!
//! A backup is opened at a size it has, so the change is applied with the backup on air. That
//! must not cost the operator the camera they picked. A suspended stream goes on waiting for it,
//! whatever sizes the backup has. And a size that camera does not have either is undone, or it
//! would stay closed for the rest of the stream.

use cerastream_core::graph::Overrides;
use cerastream_core::sources::DiscoveredDevice;
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::events::TransitionKind;
use cerastream_ipc::messages::StartParams;

use super::capture::{requested_capture_mode, CaptureLegBuild};
use super::capture_resilience::StartOrigin;
use super::held_devices::camera_unavailable;
use super::intent::Suspension;
use super::rate_adapt::count_as_back;
use super::session::{resolve_overrides, resolve_session_encode};
use super::stream_cameras::Place;
use super::{Engine, Inner, Leg};

impl Inner {
    /// Records an applied change as what the operator asked for. That ends a suspension, unless
    /// the new graph still stands in for the lost camera ([`Engine::waits_through`]).
    pub(super) fn settle_change(&mut self, intended: StartParams, running: &StartParams) {
        let suspension = self.intent.suspension.filter(|_| self.rebuild.stands_in);
        self.intent.set_intended(intended, running);
        let Some(waiting) = suspension else {
            return self.settle_deviation(None, 0);
        };
        self.settle_deviation(Some(waiting.kind), waiting.since_ms);
        if let Some(session) = self.session.as_mut() {
            let pick = session.cameras.pick().map(|own| own.id().to_owned());
            if let Some(id) = pick {
                count_as_back(session, &id);
            }
        }
    }
}

impl Engine {
    /// Whether the stream goes on waiting for the camera it lost once the change from `base` to
    /// `next`, which runs as `projection`, is applied. `suspension` is the one that this change runs
    /// under, so none if that camera is back. It goes on if the camera can send what is set and the
    /// operator still wants it in its place. In a layout, a change to a size that the camera on air
    /// has is for that one.
    pub(super) fn waits_through(
        &self,
        suspension: Option<Suspension>,
        base: &StartParams,
        next: &StartParams,
        projection: &StartParams,
    ) -> bool {
        let moved = base.input_id != next.input_id
            || base.composition != next.composition
            || base.video_passthrough != next.video_passthrough;
        if moved || suspension.is_none_or(|own| own.kind != TransitionKind::Suspend) {
            return false;
        }
        let (backup, camera, stands_in) = {
            let inner = self.inner.lock();
            let cameras = inner.cameras();
            let on_air = inner.session.as_ref().map(|session| &session.active);
            let backup = on_air.and_then(|id| cameras.place(id)?.camera());
            let camera = cameras.pick().and_then(Place::camera);
            let Some((backup, camera)) = backup.zip(camera) else {
                return false;
            };
            let stands_in = cameras.stands_in(&camera.id);
            (backup.clone(), camera.clone(), stands_in)
        };
        // It lacks what is set where it is plugged in now. At its next return it can have that again,
        // so only a change of what is asked from it decides anew.
        let asks_the_same = base.resolution == next.resolution
            && base.framerate == next.framerate
            && base.codec == next.codec
            && base.input_mode == next.input_mode
            && base.picture_shape == next.picture_shape;
        if stands_in && asks_the_same {
            return true;
        }
        let (Ok(resolved), Ok(input_mode)) = (
            resolve_session_encode(self.platform, projection),
            requested_capture_mode(next.input_mode),
        ) else {
            return false;
        };
        let build = CaptureLegBuild {
            out_caps: "",
            intent: resolved.intent,
            selected: Some(&camera.id),
            overrides: &resolved.requested,
            plan: self.plan,
            video: resolved.video,
            input_mode,
        };
        if build.lacks_the_size(&camera) {
            return false;
        }
        if next.composition.is_some() {
            return build.needs_another_size(&backup);
        }
        let resumed = StartParams {
            input_id: Some(camera.id.clone()),
            ..next.clone()
        };
        self.may_pass_through(&resumed, &resolved)
    }

    /// Whether the picked `camera` was open in another mode than the one that is set, and the graph being
    /// built has the same settings. A change that leaves them alone must not cost the picture: if no
    /// other camera opens, this one is opened like that again.
    pub(super) fn stood_in(&self, build: &CaptureLegBuild, camera: &DiscoveredDevice) -> bool {
        let inner = self.inner.lock();
        let intended = inner.intent.intended.as_ref();
        let before = intended.and_then(|own| resolve_overrides(own).ok());
        let set = |own: &Overrides| (own.resolution, own.framerate);
        let was_open = inner.rebuild.cameras.place(&camera.id);
        build.selected == Some(camera.id.as_str())
            && before.is_some_and(|before| set(&before) == set(build.overrides))
            && was_open.is_some_and(Place::is_open)
            && build.lacks_the_mode(camera)
    }

    /// Refuses a change to a size that neither the operator's camera nor an open backup has, so that
    /// it is undone. Applied, a backup at another size would keep that camera's place, and the
    /// camera would stay closed, also if it works. The operator's camera is the one the change
    /// names, or else the stream's pick, also while a backup is on air. A camera that opened has the
    /// size, whatever it lists.
    pub(super) fn refuse_a_size_no_camera_has(
        &self,
        origin: StartOrigin,
        params: &StartParams,
        build: &CaptureLegBuild,
        cameras: &[DiscoveredDevice],
        legs: &[Leg],
    ) -> Result<(), EngineError> {
        let inner = self.inner.lock();
        let rebuild = &inner.rebuild;
        let change = inner.change_in_flight && !rebuild.restoring;
        if !change || origin != StartOrigin::Operator {
            return Ok(());
        }
        let known = |id: &str| {
            let listed = cameras.iter().find(|camera| camera.id == id);
            listed.or_else(|| rebuild.cameras.place(id)?.camera())
        };
        let has_another =
            |leg: &Leg| known(&leg.id).is_some_and(|own| build.needs_another_size(own));
        let named = params.input_id.as_ref();
        let named = named.filter(|id| rebuild.picked.contains(id));
        let wanted = rebuild.followed.as_ref().or(named).map(String::as_str);
        let wanted = wanted.or_else(|| rebuild.cameras.pick().map(Place::id));
        let mut open = legs.iter().filter(|leg| leg.is_capture);
        match wanted.filter(|id| known(id).is_some_and(|own| build.lacks_the_size(own))) {
            Some(wanted) if open.all(|leg| leg.id != *wanted && has_another(leg)) => {
                Err(camera_unavailable(
                    wanted,
                    CaptureCause::NegotiationFailed,
                    "does not have the resolution that is set",
                ))
            }
            _ => Ok(()),
        }
    }
}
