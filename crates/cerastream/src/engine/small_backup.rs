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
use super::{Engine, Inner, Leg, Session};

impl Inner {
    /// What the operator had set before the change that runs.
    fn set_before(&self) -> Option<Overrides> {
        resolve_overrides(self.intent.intended.as_ref()?).ok()
    }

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

impl Session {
    /// Whether the camera of `place` lacks the format, size or rate that `params` set, so that it would be
    /// refused as the picked one. `None` if nothing tells.
    pub(super) fn lacks_what_sets(&self, place: &Place, params: &StartParams) -> Option<bool> {
        let camera = place.camera()?;
        let build = self.rebind.as_ref()?.builds.get(place.id())?;
        let build = CaptureLegBuild {
            selected: Some(&camera.id),
            overrides: &resolve_overrides(params).ok()?,
            input_mode: requested_capture_mode(params.input_mode).ok()?,
            ..build.leg_build()
        };
        // Without the requested format there is no size or rate for lacks_the_mode to check.
        let missing_format = build.input_mode.is_some()
            && super::held_devices::leg_input_kind(&build, camera).is_err();
        Some(missing_format || build.lacks_the_mode(camera))
    }

    /// The pick, if a change to `next` is for that one: it is open beside the camera on air, and only that
    /// one, which the change would ask for `kept`, lacks what is set.
    pub(super) fn only_the_pick_has(
        &self,
        next: &StartParams,
        kept: &StartParams,
    ) -> Option<&Place> {
        let pick = self.cameras.pick();
        let pick = pick.filter(|own| own.is_open() && own.id() != self.active)?;
        let on_air = self.cameras.place(&self.active)?;
        let lacks = self.lacks_what_sets(on_air, kept)? && !self.lacks_what_sets(pick, next)?;
        lacks.then_some(pick)
    }

    /// The graph runs from now on, and its pick can lack what is set, as after a change that only a backup
    /// can play. Then the pick only stands in, also if it is away: once it is back, the settings can name
    /// it by an old number, but its place tells. One that opened in exactly what is set has it, whatever
    /// it lists. What the operator switched to counts until the size changes, or a layout is set, so it
    /// `counts_no_more`. The `named` cameras are those that the change picks, which counts as much.
    ///
    /// A stream that `adapted` to a backup runs in that one's mode, which tells nothing about a pick that
    /// is away.
    pub(super) fn mark_stand_in(&mut self, counts_no_more: bool, adapted: bool, named: &[String]) {
        if counts_no_more {
            self.cameras.forget_switch();
        }
        let pick = self.cameras.pick();
        let Some(pick) = pick.filter(|own| own.is_open() || !adapted) else {
            return;
        };
        let id = pick.id().to_owned();
        let build = self.rebind.as_ref().and_then(|ctx| ctx.builds.get(&id));
        let lacks = pick.camera().zip(build).is_some_and(|(camera, own)| {
            let own = own.leg_build();
            let has_it = pick.is_open() && own.selected == Some(id.as_str());
            !has_it && own.lacks_the_mode(camera)
        });
        if lacks && named.contains(&id) {
            self.cameras.wants_as_it_is(&id);
        } else if lacks {
            self.cameras.set_stands_in(&id);
        }
    }

    /// The stream stands in for a layout, which opens its main camera in exactly what is set. So that one
    /// is asked for the same once it is back. If it refuses it only stands in, and the layout is not
    /// tried with it.
    pub(super) fn ask_as_the_layout(&mut self) {
        let Some(id) = self.cameras.pick().map(|own| own.id().to_owned()) else {
            return;
        };
        let build = self.rebind.as_mut().and_then(|ctx| ctx.builds.get_mut(&id));
        if let Some(build) = build {
            build.select(id);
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

    /// The picked one of the `cameras`, if it refused what is set and is opened in a mode of its own
    /// instead: it is not in `legs`, and it is wanted as it is.
    pub(super) fn opens_in_its_own_mode<'a>(
        &self,
        origin: StartOrigin,
        build: &CaptureLegBuild,
        cameras: &'a [DiscoveredDevice],
        legs: &[Leg],
    ) -> Option<&'a DiscoveredDevice> {
        let is_picked = |own: &&DiscoveredDevice| build.selected == Some(own.id.as_str());
        let camera = cameras.iter().find(is_picked)?;
        let refused = legs.iter().all(|leg| leg.id != camera.id) && build.lacks_the_mode(camera);
        let was_open =
            || origin == StartOrigin::Internal && self.keeps_its_own_mode(build, camera, legs);
        (refused && (was_open() || self.names_the_pick(camera, cameras))).then_some(camera)
    }

    /// Whether `camera` was open in a mode of its own already. It is opened like that again if it was on
    /// air, because a change that leaves the size alone must not cost its picture. One that was open beside
    /// a backup is needed if no other camera is in `legs`.
    fn keeps_its_own_mode(
        &self,
        build: &CaptureLegBuild,
        camera: &DiscoveredDevice,
        legs: &[Leg],
    ) -> bool {
        let inner = self.inner.lock();
        let saved = inner.set_before();
        let before = inner.rebuild.switched_preset.as_ref().filter(|_| {
            !inner.rebuild.rerated && inner.rebuild.on_air.as_ref() == Some(&camera.id)
        });
        let Some(before) = before.or(saved.as_ref()) else {
            return false;
        };
        let was = inner.rebuild.cameras.place(&camera.id);
        before.resolution == build.overrides.resolution
            && build.with(before).lacks_the_mode(camera)
            && was.is_some_and(Place::is_open)
            && (legs.is_empty() || inner.rebuild.on_air.as_ref() == Some(&camera.id))
    }

    /// Whether the change that runs names `camera`, one of the `cameras`, and that is the stream's pick. It
    /// can be back under a number that the stream does not know yet.
    fn names_the_pick(&self, camera: &DiscoveredDevice, cameras: &[DiscoveredDevice]) -> bool {
        let known = {
            let inner = self.inner.lock();
            if !inner.rebuild.named().contains(&camera.id) {
                return false;
            }
            inner.rebuild.cameras.clone()
        };
        let mut places = cameras.iter().zip(known.fill(cameras));
        let own = places.find(|(row, _)| row.id == camera.id);
        own.and_then(|(_, place)| place)
            .is_some_and(|place| known.is_pick(place.id()))
    }

    /// Refuses a change to a size or a frame rate that neither the operator's camera nor an open backup
    /// has, so that it is undone. Applied, the stream would show a picture in a mode that no camera
    /// sends, and the operator's camera would lose its place to a backup for nothing. That camera is the
    /// one the change names, or else the stream's pick, also while a backup is on air. The camera that
    /// was asked for exactly what is set has it, whatever it lists. Every other one was opened in a mode
    /// of its own, and so was the operator's camera if it `stands_in`.
    pub(super) fn refuse_what_no_camera_has(
        &self,
        origin: StartOrigin,
        params: &StartParams,
        build: &CaptureLegBuild,
        cameras: &[DiscoveredDevice],
        legs: &[Leg],
        stands_in: Option<&String>,
    ) -> Result<(), EngineError> {
        let inner = self.inner.lock();
        let rebuild = &inner.rebuild;
        if !inner.change_in_flight || rebuild.restoring || origin != StartOrigin::Operator {
            return Ok(());
        }
        let known = |id: &str| {
            let listed = cameras.iter().find(|camera| camera.id == id);
            listed.or_else(|| rebuild.cameras.place(id)?.camera())
        };
        let backup = |leg: &Leg| {
            let own = known(&leg.id);
            own.filter(|_| build.selected != Some(leg.id.as_str()) || stands_in == Some(&leg.id))
        };
        let open = legs.iter().filter(|leg| leg.is_capture);
        // After Switch, another camera cannot satisfy a rate edit. A retry
        // at the camera's own rate is not proof that it sent the new one.
        if let Some(id) = params.input_id.as_ref().filter(|id| {
            rebuild.rerated
                && rebuild.switched_preset.is_some()
                && rebuild.on_air.as_ref() == Some(id)
        }) {
            let chosen = open.clone().find(|leg| leg.id == *id);
            let other_has_rate = || {
                open.clone().any(|leg| {
                    leg.id != *id && known(&leg.id).is_some_and(|d| !build.needs_another_rate(d))
                })
            };
            let refused = chosen.is_none() && known(id).is_some_and(|d| build.lacks_the_mode(d));
            if refused
                || chosen.and_then(backup).is_some_and(|d| {
                    build.needs_another_rate(d) && (other_has_rate() || !build.lacks_the_size(d))
                })
            {
                return Err(camera_unavailable(
                    id,
                    CaptureCause::NegotiationFailed,
                    "does not have the frame rate that is set",
                ));
            }
        }
        // `None` if one of them is not known, or was asked for exactly what is set.
        let backups: Option<Vec<_>> = open.map(backup).collect();
        let Some(backups) = backups else {
            return Ok(());
        };
        let named = params.input_id.as_ref();
        let named = named.filter(|id| rebuild.picked.contains(id));
        let wanted = rebuild.followed.as_ref().or(named).map(String::as_str);
        let wanted = wanted.or_else(|| rebuild.cameras.pick().map(Place::id));
        let Some((id, wanted)) = wanted.and_then(|id| Some((id, known(id)?))) else {
            return Ok(());
        };
        // One that lacked what was set before too loses nothing by another rate.
        let had_it = |before: Overrides| !build.with(&before).lacks_the_mode(wanted);
        let loses_the_rate = rebuild.rerated
            && build.lacks_the_mode(wanted)
            && inner.set_before().is_some_and(had_it);
        let mut backups = backups.into_iter();
        let what = if rebuild.resized
            && build.lacks_the_size(wanted)
            && backups.clone().all(|own| build.needs_another_size(own))
        {
            "resolution"
        } else if loses_the_rate && backups.all(|own| build.needs_another_rate(own)) {
            "frame rate"
        } else {
            return Ok(());
        };
        Err(camera_unavailable(
            id,
            CaptureCause::NegotiationFailed,
            &format!("does not have the {what} that is set"),
        ))
    }
}
