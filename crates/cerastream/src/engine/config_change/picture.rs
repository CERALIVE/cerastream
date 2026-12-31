//! Keep the on-air picture distinct from the camera the operator picked.
//! Do not claim a change while waiting for video. A claim suppresses loss
//! supervision and would prevent the outgoing SRT reader from recovering.
use super::{
    merge_delta, recovery, ChangeConfigParams, DeviceKind, DiscoveredDevice, Engine, EngineError,
    Inner, StartParams, StreamState,
};
use crate::engine::change_policy::chooses_format;
use crate::engine::{capture, held_devices, output_size, session};
use cerastream_ipc::messages::PictureShape;
use std::time::Instant;

pub(super) struct Picture {
    generation: u64,
    changes: u64,
    picks: u64,
    active: String,
    camera: Option<DiscoveredDevice>,
    // None means the camera must be released before it can change mode.
    aspect: Option<(u32, u32)>,
}

pub(super) fn check_video(inner: &Inner) -> Result<(), EngineError> {
    if inner
        .session
        .as_ref()
        .and_then(|s| s.srt.as_ref())
        .is_some_and(|s| s.has_no_video(Instant::now()))
    {
        return Err(EngineError::SrtInputUnavailable);
    }
    Ok(())
}

impl Inner {
    // A graph can start on a spare without an automatic pad switch. In that
    // case there is no failover event to carry the pick through the next open.
    pub(super) fn projects_cover(
        &self,
        route: Option<&recovery::Route>,
        projection: &StartParams,
    ) -> bool {
        let rebuild = &self.rebuild;
        route.is_some_and(|r| !r.unconfirmed && !r.is_recovering())
            && projection.composition.is_none()
            && projection.input_id == rebuild.on_air
            && rebuild
                .cameras
                .pick()
                .is_some_and(|pick| Some(pick.id()) != rebuild.on_air.as_deref())
    }

    pub(super) fn restore_cover_home(&mut self, route: &recovery::Route) {
        // join_cameras kept the pick but the new graph starts with its
        // serving camera as home. Restore the pick under its current name.
        if !self.rebuild.stands_in || route.is_recovering() {
            return;
        }
        if let Some(session) = &mut self.session {
            let home = session.cameras.pick().map(|pick| pick.id().to_owned());
            session.cameras.set_home(home.as_deref());
        }
    }
}

impl Picture {
    pub(super) fn check(&self, inner: &Inner) -> Result<(), EngineError> {
        if inner.counter != self.generation
            || inner.change_counter != self.changes
            || inner.intent.camera_order != self.picks
            || inner.change_in_flight
            || inner.state != StreamState::Streaming
            || inner
                .current_record()
                .is_some_and(|record| record.cause().is_some())
        {
            return Err(EngineError::NotStreaming);
        }
        check_video(inner)?;
        if inner
            .session
            .as_ref()
            .is_none_or(|s| s.active != self.active)
        {
            return Err(EngineError::NotStreaming);
        }
        Ok(())
    }

    pub(super) fn cameras(&self, cameras: Vec<DiscoveredDevice>) -> Vec<DiscoveredDevice> {
        held_devices::put_back(cameras, self.camera.as_slice())
    }
}

pub(super) fn reason(error: EngineError) -> String {
    match error {
        EngineError::NoPictureToMatch => "no-picture-to-match".into(),
        EngineError::SourceOrientationUnavailable => "source-orientation-unavailable".into(),
        other => other.to_string(),
    }
}

impl Engine {
    /// Claim first so a superseded measurement can cancel. A native call may
    /// outlive that cancellation, or even a previous refusal. Do not make
    /// teardown of the working program the first place we wait for it.
    pub(super) async fn await_picture_release(&self) -> Result<(), EngineError> {
        let inputs = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            session.native.inputs.clone()
        };
        // The claim excludes new measurements until we return or settle.
        tokio::time::timeout(crate::engine::mic_routes::RELEASE_WAIT, async {
            while inputs.try_open().is_none() {
                tokio::time::sleep(output_size::measure::SLICE).await;
            }
        })
        .await
        .map_err(|_| EngineError::AlreadyStreaming)
    }

    pub(super) fn apply_size(
        &self,
        delta: &ChangeConfigParams,
        merged: &mut StartParams,
        read: Option<Picture>,
    ) -> Result<(), EngineError> {
        if merged.picture_shape.is_none() {
            return Ok(());
        }
        check_video(&self.inner.lock())?;
        if let Some(aspect) = read.and_then(|p| p.aspect) {
            return self.lock_picture(merged, aspect);
        }
        if delta.picture_shape.is_none() && delta.resolution.is_some() {
            if let Some(tier) = session::resolve_overrides(merged)?.resolution {
                output_size::refit(merged, tier)?;
            }
        }
        self.lock_output(merged)
    }

    /// A format that is chosen now is for the camera that this change opens in it.
    pub(super) fn bind_format(
        &self,
        base: &StartParams,
        delta: &ChangeConfigParams,
        projection: &mut StartParams,
        merged: &mut StartParams,
    ) {
        if chooses_format(base, delta, merged) {
            projection.format_owner =
                capture::resolve::format_owner(projection, &self.build_cameras());
            merged.format_owner.clone_from(&projection.format_owner);
        }
    }

    pub(super) fn apply_orientation(
        &self,
        delta: &ChangeConfigParams,
        route: Option<&recovery::Route>,
        projection: &mut StartParams,
        merged: &mut StartParams,
    ) -> Result<(), EngineError> {
        use capture::{network_leg, orientation, CaptureIntent};

        if projection.orientation_owner.is_some() {
            let intent = capture::capture_intent_from_pipeline(&projection.pipeline)?;
            if intent != CaptureIntent::TestPattern && network_leg(intent).is_none() {
                let cameras = self.build_cameras();
                let inherited = {
                    let inner = self.inner.lock();
                    if let Some(session) = inner
                        .session
                        .as_ref()
                        .filter(|_| !route.is_some_and(|r| r.unconfirmed))
                    {
                        session.remember_running_cameras(projection);
                    }
                    inner.rebuild.program_default(projection)
                };
                orientation::apply_camera_delta(
                    self.platform,
                    projection,
                    delta,
                    &cameras,
                    inherited,
                )?;
                let input = self.picture_input(projection, &cameras)?;
                if let Some(device) = input.camera.as_ref() {
                    orientation::remember(projection, device, input.exact);
                }
            } else {
                orientation::apply_camera_delta(self.platform, projection, delta, &[], None)?;
            }
            if !route.is_some_and(|r| r.unconfirmed && r.is_recovering()) {
                merged
                    .orientation_owner
                    .clone_from(&projection.orientation_owner);
                merged.source_orientation = projection.source_orientation;
            }
        }
        Ok(())
    }

    pub(super) async fn read_before_change(
        &self,
        delta: &ChangeConfigParams,
    ) -> Result<Option<Picture>, EngineError> {
        if delta.picture_shape != Some(PictureShape::MatchFeed) {
            return Ok(None);
        }
        let picked = delta.input_id.clone().flatten();
        let mut cameras = self.stream_devices(picked.as_slice());
        cameras.retain(|d| d.kind == DeviceKind::Video);
        cameras.sort_by(|a, b| a.id.cmp(&b.id));
        let (mut picture, mut params) = {
            let inner = self.inner.lock();
            if inner.change_in_flight {
                return Err(EngineError::AlreadyStreaming);
            }
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let running = inner
                .current_params
                .as_ref()
                .ok_or(EngineError::NotStreaming)?;
            if delta
                .stream_id
                .as_ref()
                .is_some_and(|id| !inner.is_current_stream(id))
            {
                return Err(EngineError::NotStreaming);
            }
            let picture = Picture {
                generation: inner.counter,
                changes: inner.change_counter,
                picks: inner.intent.camera_order,
                active: session.active.clone(),
                camera: None,
                aspect: None,
            };
            picture.check(&inner)?;
            let mut merged = merge_delta(&inner.intent.merge_base(running), delta);
            let proven = self.known_good.lock().confirmed_target();
            if let Some(mut route) = recovery::select(&inner, delta, &cameras, proven.as_ref())? {
                merged = route.candidate(delta, &mut merged)?;
            }
            if !inner.intent.unconfirmed {
                session.remember_running_cameras(&mut merged);
            }
            (picture, merged)
        };
        capture::orientation::apply_camera_delta(
            self.platform,
            &mut params,
            delta,
            &cameras,
            None,
        )?;
        self.lock_output(&mut params)?;
        let input = self.picture_input(&params, &cameras)?;
        let intent = capture::capture_intent_from_pipeline(&params.pipeline)?;
        let id = if let Some(camera) = &input.camera {
            camera.id.as_str()
        } else if let Some((source, _)) = capture::network_leg(intent) {
            source.as_str()
        } else {
            return Err(EngineError::NoPictureToMatch);
        };
        let (live, build, actual, passthrough_codec, slot, _input, _opening) = {
            let inner = self.inner.lock();
            picture.check(&inner)?;
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let live = session.live_picture(id);
            let build = session
                .rebind
                .as_ref()
                .and_then(|ctx| ctx.builds.get(id))
                .cloned();
            let slot = session.native.inputs.clone();
            let input = slot.try_measure().ok_or(EngineError::AlreadyStreaming)?;
            let opening = session
                .native
                .steps()
                .open()
                .ok_or(EngineError::NotStreaming)?;
            let actual = session
                .legs
                .iter()
                .find(|leg| leg.id == id)
                .and_then(crate::engine::session_switch::negotiated_capture_mode)
                .or_else(|| {
                    let camera = session.passthrough_camera.as_ref()?;
                    let (w, h) = output_size::pixels(&session.encode_resolution)?;
                    (camera.id == id).then_some((w, h, session.encode_framerate))
                });
            let codec = session
                .passthrough_camera
                .as_ref()
                .and_then(|_| session.input_codec.lock().clone());
            (live, build, actual, codec, slot, input, opening)
        };
        if !slot.released() {
            return Err(EngineError::AlreadyStreaming);
        }
        if let Some(camera) = input.camera.as_ref() {
            if held_devices::attachment_moved(camera) || self.camera_held(camera) {
                return Err(EngineError::NoPictureToMatch);
            }
            if live.is_some() {
                let current = build
                    .as_ref()
                    .map(|b| held_devices::leg_input_kind(&b.leg_build(), camera))
                    .transpose()?;
                let same_format = match current.as_ref() {
                    Some(kind) => kind.tag() == input.kind.tag(),
                    None => {
                        held_devices::releases_v4l2_node(&input.kind)
                            && passthrough_codec == capture::capture_input_codec_token(&input.kind)
                    }
                };
                let same_mode = match input.exact {
                    Some(m) => actual == Some((m.size.0, m.size.1, m.fps())),
                    None => current.as_ref().is_none_or(|kind| kind == &input.kind),
                };
                let changed = !same_format || !same_mode;
                if changed {
                    return Ok(Some(picture));
                }
            }
            if held_devices::releases_v4l2_node(&input.kind) {
                picture.camera = Some(camera.clone());
            }
        }
        let result = match live {
            Some(live) => live.next(|| picture.check(&self.inner.lock())).await,
            None => {
                slot.read(self, input, || picture.check(&self.inner.lock()).is_err())
                    .await
            }
        };
        picture.check(&self.inner.lock())?;
        picture.aspect = Some(result?);
        Ok(Some(picture))
    }
}
