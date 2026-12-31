//! Keep the program output separate from the camera preset during live rebuilds.

use cerastream_core::graph::{config_mapping, Overrides, Resolution};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::events::{SuspensionKind, TransitionKind};
use cerastream_ipc::messages::StartParams;

use super::capture::resolve::is_for_another;
use super::capture::{
    capture_intent_from_pipeline, orientation, requested_capture_mode, CaptureIntent,
    CaptureLegBuild,
};
use super::capture_resilience::StartOrigin;
use super::held_devices::{camera_unavailable, Rebuild};
use super::rate_adapt::count_as_back;
use super::session::{resolve_overrides, resolve_session_encode};
use super::stream_cameras::Place;
use super::{Engine, Inner, Leg, Session, SessionMode};

pub(super) struct RunningGeometry {
    capture: Overrides,
    program_default: Option<(CaptureIntent, Resolution)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputEdit {
    Encoded,
    Passthrough,
    // The running graph already encodes. A returning camera must still
    // prove the requested native mode, even if it cannot pass it through.
    SuspendedPassthrough,
}

impl Rebuild {
    /// Even strict undo needs the previous encoder size, not a new default
    /// chosen by the camera that happened to be on air after Switch.
    pub(super) fn program_default(&self, params: &StartParams) -> Option<Resolution> {
        if params.resolution.is_some()
            || params.picture_shape.is_some()
            || params.composition.is_some()
            || !self.restoring && !self.program_output()
        {
            return None;
        }
        let (prior, tier) = self.ran_with.as_ref()?.program_default?;
        let intent = capture_intent_from_pipeline(&params.pipeline).ok()?;
        (prior == intent || intent == CaptureIntent::Auto).then_some(tier)
    }

    /// A rollback uses the previous program, not the edit that just failed.
    pub(super) fn program_output(&self) -> bool {
        if self.restoring {
            return self.cameras.program_output;
        }
        match self.output_edit {
            Some(OutputEdit::Encoded) => true,
            Some(OutputEdit::Passthrough | OutputEdit::SuspendedPassthrough) => false,
            None => self.cameras.program_output,
        }
    }
}

impl Inner {
    pub(super) fn running_geometry(&self, session: &Session) -> Option<RunningGeometry> {
        let params = self.current_params.as_ref()?;
        let capture = resolve_overrides(params).ok()?;
        let program_default = if capture.resolution.is_none()
            && params.picture_shape.is_none()
            && session.mode == SessionMode::Transcode
            && !self.intent.unconfirmed
            && self.suspended_pick().is_none()
            && session
                .legs
                .iter()
                .any(|leg| leg.is_capture && leg.id == session.active)
        {
            capture_intent_from_pipeline(&params.pipeline)
                .ok()
                .zip(config_mapping::resolution_from_wire(&session.encode_resolution).ok())
        } else {
            None
        };
        Some(RunningGeometry {
            capture,
            program_default,
        })
    }

    /// A change during suspension can have proved the stand-in, not the layout.
    pub(super) fn restores_layout_stand_in(&self, proven: &StartParams) -> bool {
        let waiting = self.intent.suspension;
        proven.composition.is_none()
            && (self.intent.waiting_for_inset
                || waiting
                    .is_some_and(|s| s.suspension_kind == SuspensionKind::CompositionPrimaryAbsent))
    }

    /// What the operator had set before the change that runs.
    fn set_before(&self) -> Option<Overrides> {
        resolve_overrides(self.intent.intended.as_ref()?).ok()
    }

    /// Records an applied change as what the operator asked for. That ends a suspension, unless
    /// the new graph still stands in for the lost camera ([`Engine::waits_through`]).
    pub(super) fn settle_change(
        &mut self,
        intended: StartParams,
        running: &StartParams,
        now_ms: u64,
    ) {
        let waiting = self.intent.suspension;
        let layout = intended.composition.is_some();
        // A proven main-only projection can resolve Auto differently from
        // the old layout. Commit its places, not a named preference.
        if let (None, Some(pair), Some(main), None, Some(session)) = (
            &intended.input_id,
            &intended.composition,
            &running.input_id,
            &running.composition,
            &mut self.session,
        ) {
            if main != &pair.secondary_input_id {
                session.cameras.set_picks(&[main, &pair.secondary_input_id]);
            }
        }
        self.intent.set_intended(intended, running);
        if !self.rebuild.stands_in || (!layout && waiting.is_none()) {
            return self.settle_deviation(None, 0);
        }
        let kind = waiting.map_or(TransitionKind::Suspend, |s| s.kind);
        self.settle_deviation(Some(kind), waiting.map_or(now_ms, |s| s.since_ms));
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
        // The pick may already be serving the adapted output after the cover
        // dropped. Restoring program size on that leg is not another cut.
        let serving = self.cameras.program_output && self.active == place.id();
        Some(missing_format || !serving && build.lacks_the_mode(camera))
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
    /// it by an old number, but its place tells. Only a layout replaces a manual switch.
    ///
    /// A stream that `adapted` to a backup runs in that one's mode, which tells nothing about a pick that
    /// is away.
    pub(super) fn mark_stand_in(&mut self, counts_no_more: bool, adapted: bool, named: &[String]) {
        if counts_no_more {
            self.cameras.forget_switch();
        }
        // A converted layout still needs both members, not a native main.
        let program = self.cameras.program_output;
        if program && (counts_no_more || self.composition.is_some()) {
            return;
        }
        let pick = self.cameras.pick();
        let Some(pick) = pick.filter(|own| own.is_open() || !adapted) else {
            return;
        };
        let id = pick.id().to_owned();
        if pick
            .camera()
            .is_some_and(|own| self.leads_as_it_is(&id, own))
        {
            return;
        }
        let build = self.rebind.as_ref().and_then(|ctx| ctx.builds.get(&id));
        let lacks = pick.camera().zip(build).is_some_and(|(camera, own)| {
            let own = own.leg_build();
            if program {
                // The ranker pins this open. A different direction's offer
                // cannot make the established tuple native to the program.
                let request = own.overrides;
                let opened = orientation::bound(request, camera).and_then(|p| p.opened);
                if let (Some((w, h, n, d)), Some(tier), Some(rate)) =
                    (opened, request.resolution, request.framerate)
                {
                    let mode = orientation::ExactMode {
                        size: (w, h),
                        rate: (n, d),
                    };
                    let (long, short) = tier.dims();
                    let size = if h > w { (short, long) } else { (long, short) };
                    return !orientation::matches_output(mode, size, rate);
                }
            }
            // A program route retains the preset owner even when the open
            // used another size or rate. Only a strict open proves the pair.
            let has_it = !program && pick.is_open() && own.selected == Some(id.as_str());
            !has_it && own.lacks_the_mode(camera)
        });
        if (program || lacks) && named.contains(&id) {
            self.cameras.wants_as_it_is(&id);
        } else if lacks {
            self.cameras.set_stands_in(&id);
        }
    }

    /// Whether a layout opens `camera` of the route `id` in a mode of its own, also as the main one,
    /// because the settings were chosen for another one. Such an open is a full return.
    pub(super) fn leads_as_it_is(&self, id: &str, camera: &DiscoveredDevice) -> bool {
        let build = self.rebind.as_ref().and_then(|ctx| ctx.builds.get(id));
        self.cameras.for_layout
            && build.is_some_and(|own| is_for_another(own.leg_build().overrides, camera))
    }

    /// The stream stands in for a layout, which opens the camera that the settings are for in exactly them.
    /// So that one is asked for the same once it is back. If it refuses it only stands in, and the layout
    /// is not tried with it.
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
    /// operator still wants it in its place. A layout waits for its ordered pair,
    /// independently of the mode the temporary camera can send.
    pub(super) fn waits_through(
        &self,
        suspension: Option<TransitionKind>,
        base: &StartParams,
        next: &StartParams,
        projection: &StartParams,
    ) -> bool {
        // A reduced graph owes the accepted pair, even when neither
        // camera keeps its previous role. Only removal cancels that layout.
        if next.composition.is_some() {
            return projection.composition.is_none();
        }
        if base.composition.is_some()
            || suspension != Some(TransitionKind::Suspend)
            || base.video_passthrough != next.video_passthrough
            || base.input_id != next.input_id
        {
            return false;
        }
        let (camera, stands_in) = {
            let inner = self.inner.lock();
            let cameras = inner.cameras();
            let on_air = inner.session.as_ref().map(|session| &session.active);
            let backup = on_air.and_then(|id| cameras.place(id)?.camera());
            let camera = cameras.pick().and_then(Place::camera);
            let Some((_, camera)) = backup.zip(camera) else {
                return false;
            };
            let stands_in = cameras.stands_in(&camera.id);
            (camera.clone(), stands_in)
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
        let resumed = StartParams {
            input_id: Some(camera.id.clone()),
            ..next.clone()
        };
        self.may_pass_through(&resumed, &resolved)
    }

    /// The selected one of the `cameras`, if it refused what is set and is opened in a mode of its own
    /// instead: it is not in `legs`, and it is wanted as it is.
    pub(super) fn opens_in_its_own_mode<'a>(
        &self,
        build: &CaptureLegBuild,
        cameras: &'a [DiscoveredDevice],
        legs: &[Leg],
    ) -> Option<&'a DiscoveredDevice> {
        let is_selected = |own: &&DiscoveredDevice| build.selected == Some(own.id.as_str());
        let camera = cameras.iter().find(is_selected)?;
        let refused = legs.iter().all(|leg| leg.id != camera.id) && build.lacks_the_mode(camera);
        let is_wanted =
            || self.keeps_its_own_mode(build, camera, legs) || self.names_the_pick(camera, cameras);
        (refused && is_wanted()).then_some(camera)
    }

    /// Whether `camera` was open in a mode of its own already. It is opened like that again if it was on
    /// air, because a change that leaves the size alone must not cost its picture. That can be a backup
    /// too: a change of the source asks the camera on air. One that was open beside a backup is needed if
    /// no other camera is in `legs`.
    fn keeps_its_own_mode(
        &self,
        build: &CaptureLegBuild,
        camera: &DiscoveredDevice,
        legs: &[Leg],
    ) -> bool {
        let inner = self.inner.lock();
        let Some(before) = &inner.rebuild.ran_with else {
            return false;
        };
        let was = inner.rebuild.cameras.place(&camera.id);
        before.capture.resolution == build.overrides.resolution
            && build.with(&before.capture).lacks_the_mode(camera)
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

    /// A suspended passthrough source still needs its native mode on return.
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
        if rebuild.output_edit != Some(OutputEdit::SuspendedPassthrough)
            || rebuild.restoring
            || origin != StartOrigin::Operator
        {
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
        let loses_the_rate = inner
            .intent
            .intended
            .as_ref()
            .is_some_and(|p| p.framerate != params.framerate)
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
