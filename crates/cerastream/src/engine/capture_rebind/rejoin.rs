//! A returned camera's rejoin outside `inner`: the probe and realize, then the
//! commit back under `inner` against the session that asked.

use super::*;
use crate::engine::capture_resilience::Rejoin;
use crate::engine::passthrough_suspend::NamedPrimary;

impl Engine {
    /// One rejoin, from its first open to its commit. `list-devices` keeps naming the
    /// camera meanwhile ([`CaptureRebindCtx::reopening`]).
    pub(super) fn run_rebind_job(&self, job: &RebindJob, custody: &JobCustody) -> Vec<Event> {
        self.record_opening(job, Opener::Rejoin);
        let (job, leg) = self.realize_rebind_job(job, custody);
        let notices = self.commit_rebind_job(job, leg);
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut();
        if let Some(session) = session.filter(|session| session.session_id == job.session_id) {
            session.opening_over(&job.device.id, Opener::Rejoin);
        }
        notices
    }

    /// `job` is about to open its camera, which no leg holds until the job is committed.
    pub(super) fn record_opening(&self, job: &RebindJob, by: Opener) {
        let Some(camera) = held_for(&job.build.leg_build(), &job.device) else {
            return;
        };
        let mut inner = self.inner.lock();
        let session = inner.session.as_mut();
        let session = session.filter(|session| session.session_id == job.session_id);
        if let Some(ctx) = session.and_then(|session| session.rebind.as_mut()) {
            ctx.keep_listed(camera, by, None);
        }
    }

    /// The UNLOCKED half: probe the returned device and, when it is playable,
    /// realize its leg. This is the part that waits on GStreamer. The answer is for
    /// the job that ran last: a picked camera that refuses can still stand in.
    fn realize_rebind_job<'job>(
        &self,
        job: &'job RebindJob,
        custody: &JobCustody,
    ) -> (&'job RebindJob, Option<RealizedCaptureLeg>) {
        match self.realize_rebind_job_result(job, custody) {
            Err(_) => (job, None),
            Ok(ProbedCaptureLeg::Playable(leg)) => (job, Some(leg)),
            Ok(ProbedCaptureLeg::Unavailable(cause)) => {
                if let Some(stand_in) = &job.stand_in {
                    return self.realize_rebind_job(stand_in, custody);
                }
                let notice = {
                    let mut inner = self.inner.lock();
                    inner
                        .session
                        .as_mut()
                        .filter(|session| session.session_id == job.session_id)
                        .and_then(|session| session.rebind.as_mut())
                        .and_then(|ctx| {
                            let previous = ctx.capture_causes.insert(job.route_id.clone(), cause);
                            (previous != Some(cause)).then(|| {
                                capture_degraded_notice(
                                    &job.device.id,
                                    "capture renegotiation refused",
                                    Some(cause),
                                )
                            })
                        })
                };
                if let Some(notice) = notice {
                    self.publish(notice);
                }
                (job, None)
            }
        }
    }

    fn realize_rebind_job_result(
        &self,
        job: &RebindJob,
        custody: &JobCustody,
    ) -> Result<ProbedCaptureLeg, EngineError> {
        let outcome = self.realize_capture_leg_probed(
            &job.pipeline,
            &job.target,
            &job.build.leg_build(),
            &job.device,
            job.index,
            CaptureProbe::Rebind(custody, &job.inputs),
        );
        {
            let mut inner = self.inner.lock();
            if let Some(session) = inner
                .session
                .as_mut()
                .filter(|session| session.session_id == job.session_id)
            {
                if let Some(ctx) = session.rebind.as_mut() {
                    ctx.record_self_release(&job.route_id, &session.cameras);
                }
            }
        }
        let leg = match outcome? {
            ProbedCaptureLeg::Playable(leg) => leg,
            unavailable => return Ok(unavailable),
        };
        // The probe's checks ran before this leg was built: a camera that has left
        // its verified attachment since is refused before it opens.
        let mut refused = moved_leg(&leg.elements, &job.device);
        let owner = super::super::launch_watch::watch(&job.pipeline)
            .filter(|g| g.armed() && matches!(job.target, CaptureLegTarget::Switch(_)));
        let discard = |leg: RealizedCaptureLeg| {
            if let Some(graph) = &owner {
                graph.forget(&leg.sink_pad);
            }
            discard_realized_leg(job, Some(leg), &self.kept_capture);
        };
        if let Some(graph) = &owner {
            if let Err(error) = graph.register(&leg.sink_pad, &leg.elements, true) {
                discard(leg);
                return Err(error);
            }
        }
        // Observe this open, not the throwaway probe or the program's backup.
        // Arm before activation: the first push can precede sync's return.
        let (sent, picture) = std::sync::mpsc::sync_channel(1);
        let watch = leg
            .sink_pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let _ = sent.try_send(());
                gst::PadProbeReturn::Ok
            });
        // Activate consumers before a live source can push into an inactive pad.
        // Each start is its own admission: once a Stop matches or a pick wants the
        // slot, none follows. A leg that fails to start is not brought back.
        for element in leg.elements.iter().rev() {
            if refused.is_some() {
                break;
            }
            let start = custody.next::<op::Activate>("rejoin-activate");
            let _start = match start.and_then(|start| job.unless_picked(start)) {
                Ok(start) => start,
                Err(error) => {
                    discard(leg);
                    return Err(error);
                }
            };
            if element.sync_state_with_parent().is_err() {
                refused = Some(CaptureCause::NegotiationFailed);
            }
        }
        // A graph still assembled in NULL has no running sources. Every live
        // graph must deliver a buffer to this exact input before it can rejoin.
        let mut outcome = Ok(refused);
        if refused.is_none() && job.pipeline.current_state() != gst::State::Null {
            #[cfg(test)]
            crate::engine::composition::reach(&job.pipeline, "rejoin-picture", false);
            outcome = job
                .shows_picture(&picture)
                .map(|shown| (!shown).then_some(CaptureCause::NoSignal));
        }
        if let Some(watch) = watch {
            leg.sink_pad.remove_probe(watch);
        }
        match outcome {
            Ok(None) => Ok(ProbedCaptureLeg::Playable(leg)),
            Ok(Some(cause)) => {
                discard(leg);
                Ok(ProbedCaptureLeg::Unavailable(cause))
            }
            Err(error) => {
                discard(leg);
                Err(error)
            }
        }
    }

    /// Reacquire the lock and commit — but only if the answer is still ABOUT the
    /// session that asked, and that session still wants this device back.
    ///
    /// Both conditions are real ([`RebindJob::wanted`]): a `stop` or a `change-config` can
    /// replace the session while the probe runs, and the bus-error degrade path can move the
    /// device meanwhile. A leg realized for a session that no longer exists is torn
    /// back out rather than spliced into whatever is live now.
    fn commit_rebind_job(&self, job: &RebindJob, leg: Option<RealizedCaptureLeg>) -> Vec<Event> {
        let mut notices = Vec::new();
        let mut inner = self.inner.lock();
        let owner = super::super::launch_watch::watch(&job.pipeline)
            .filter(|g| g.armed() && matches!(job.target, CaptureLegTarget::Switch(_)));
        let failed = owner
            .as_ref()
            .zip(leg.as_ref())
            .is_some_and(|(g, l)| !g.commit_open(&l.sink_pad, &job.route_id, &job.device.id));
        if failed || !job.wanted(&inner) {
            if let Some((graph, l)) = owner.as_ref().zip(leg.as_ref()) {
                graph.forget(&l.sink_pad);
            }
            drop(inner);
            discard_realized_leg(job, leg, &self.kept_capture);
            return notices;
        }
        let layout = inner
            .intent
            .intended
            .as_ref()
            .is_some_and(|params| params.composition.is_some());
        let Some(session) = inner.session.as_mut() else {
            return notices;
        };
        let Some(leg) = leg else {
            // One that left for a pick did not fail, also when that change is over by now.
            let ctx = session.rebind.as_mut();
            if let Some(ctx) = ctx.filter(|_| !job.inputs.picked()) {
                let now = ctx.now();
                ctx.lanes
                    .entry(job.route_id.clone())
                    .or_default()
                    .on_failed_probe(now);
            }
            return notices;
        };
        let mut edits = CameraEdits::default();
        match commit_attached(&mut notices, session, job, leg, &mut edits) {
            Ok(()) => {
                edits.report(session);
                // opened clears the old mark. Check the new attachment against
                // the retained program route, not the tuple used for this open.
                if !layout
                    && session.cameras.program_output
                    && session.cameras.is_pick(&job.device.id)
                {
                    session.mark_stand_in(false, false, &[]);
                }
                self.follow_rejoined_camera(&mut inner, job);
                drop(inner);
                edits.run(
                    Some(&self.kept_capture),
                    Some((&self.inner, crate::engine::authority::CutIn::Camera)),
                );
            }
            Err(leg) => {
                if let Some(graph) = &owner {
                    graph.forget(&leg.sink_pad);
                }
                drop(inner);
                discard_realized_leg(job, Some(leg), &self.kept_capture);
            }
        }
        notices
    }

    // Only a successfully attached, identity-verified successor may move
    // the bindings. Rebuilds clone stream parameters, not the rejoined leg.
    fn follow_rejoined_camera(&self, inner: &mut crate::engine::Inner, job: &RebindJob) {
        self.move_layout(inner, &job.route_id, &job.device.id);
        // Suspended passthrough resumes its camera under the ID that was picked, unless another
        // camera of the stream has that number and this one was set aside.
        let waited_under = job.route_id.trim_end_matches('\'');
        let set_aside = stable_identity(&job.device).as_deref() == Some(waited_under);
        let suspended = inner.suspended_pick().is_some() && !set_aside;
        let record = inner.session.as_mut().map(|session| &mut session.cameras);
        let resumes = record
            .filter(|_| suspended && job.route_id != job.device.id)
            .is_some_and(|record| record.resumes_as(&job.device.id, &job.route_id));
        if !resumes {
            self.move_picks(inner, &job.route_id, &job.device.id);
        }
        let follow = |params: &mut cerastream_ipc::messages::StartParams| {
            let Some(owner) = params.orientation_owner.as_mut() else {
                return;
            };
            if crate::engine::capture::orientation::owns(&owner.id, &owner.identity, &job.device) {
                // A camera that was set aside returns by its identity, not by its old number.
                let known = [
                    std::mem::replace(&mut owner.id, job.device.id.clone()),
                    job.route_id.clone(),
                ];
                let input = params.input_id.as_ref();
                if job.route_id != job.device.id && input.is_some_and(|id| known.contains(id)) {
                    params.input_id = Some(job.device.id.clone());
                }
            }
        };
        stored_settings(inner).for_each(&follow);
        inner.rate_adapt_projection.iter_mut().for_each(&follow);
        self.known_good.lock().update_camera_bindings(follow);
    }

    /// Without a layout, every stored name of the camera `from` moves to `to`: any other
    /// camera can get the old number.
    fn move_picks(&self, inner: &mut crate::engine::Inner, from: &str, to: &str) {
        let follow = |id: &mut String| {
            if id == from {
                to.clone_into(id);
            }
        };
        let follow_params = |params: &mut cerastream_ipc::messages::StartParams| {
            if params.composition.is_none() {
                params.input_id.iter_mut().for_each(follow);
            }
        };
        let mut known_good = self.known_good.lock();
        known_good.update_camera_bindings(follow_params);
        known_good.update_mode_owner(follow);
        stored_settings(inner).for_each(follow_params);
        inner
            .rate_adapt_projection
            .iter_mut()
            .for_each(follow_params);
        let queued = inner.intent.pending.as_mut();
        let restored = queued.and_then(|request| request.restore_input_id.as_mut());
        restored.into_iter().for_each(follow);
    }

    /// A layout names its cameras by IDs that change with their numbers: moves the one that
    /// `from` names to `to`, in the live layout and in every stored one.
    fn move_layout(&self, inner: &mut crate::engine::Inner, from: &str, to: &str) {
        let follow = |params: &mut cerastream_ipc::messages::StartParams| {
            let Some(layout) = params.composition.as_mut() else {
                return;
            };
            if layout.secondary_input_id == from {
                to.clone_into(&mut layout.secondary_input_id);
            }
            if params.input_id.as_deref() == Some(from) {
                params.input_id = Some(to.to_owned());
            }
        };
        if let Some(session) = inner.session.as_mut() {
            if let Some(live) = session.composition.as_mut() {
                if session.active == from {
                    to.clone_into(&mut session.active);
                }
                if live.primary_input_id == from {
                    to.clone_into(&mut live.primary_input_id);
                }
                if live.secondary_input_id == from {
                    let mut layout = live.config().clone();
                    to.clone_into(&mut layout.secondary_input_id);
                    live.commit(layout);
                }
            }
        }
        stored_settings(inner).for_each(&follow);
        self.known_good.lock().update_camera_bindings(follow);
    }

    /// Suspended passthrough means its camera by the ID that was picked, also once that is back
    /// under another number. From now on it is known as `id` instead, by every stored name.
    fn end_picked_name(&self, inner: &mut crate::engine::Inner, id: &str) {
        let Some(session) = inner.session.as_mut() else {
            return;
        };
        let Some(picked) = session.cameras.picked_name().map(str::to_owned) else {
            return;
        };
        session.cameras.forget_picked_name();
        self.move_picks(inner, &picked, id);
    }

    /// Whether the camera passthrough lost is back for the change that runs: the stream that stands in
    /// has it open again in the mode that is set, or the change picks it from discovery's rows. It is
    /// known by the number the change picks it by from now on.
    pub(in crate::engine) fn passthrough_pick(
        &self,
        primary: Option<&str>,
    ) -> (bool, Option<NamedPrimary>) {
        let video = capture_video_devices(&self.device_registry_guard());
        let (rows, returns) = self.returning_cameras(video);
        let mut inner = self.inner.lock();
        let Some(pick) = inner.suspended_pick() else {
            return (false, None);
        };
        let (own, is_open, is_back) = (pick.id().to_owned(), pick.is_open(), pick.is_back());
        let is_own = |id: &&String| is_open && **id == own || returns.place_of(id) == Some(&own);
        let Some(id) = inner.rebuild.picked.iter().find(is_own).cloned() else {
            // Apply can beat the next rejoin pass. Do not let rollback restore
            // passthrough under a number that now belongs to a backup.
            if !is_open {
                self.release_taken_name(&mut inner, &returns);
            }
            return (is_back, None);
        };
        // A changed inset also appears in picked. Only the primary chooses the undo.
        let camera = if is_open && id == own {
            pick.camera()
        } else {
            rows.iter().find(|row| row.id == id)
        };
        let unit = camera.and_then(|row| row.usb_attachment.clone());
        self.end_picked_name(&mut inner, &id);
        if let Some(session) = inner.session.as_mut() {
            session.rename_waiting(&own, &id);
        }
        let named = unit.filter(|_| primary == Some(id.as_str()));
        (true, named.map(|unit| NamedPrimary { id, unit }))
    }

    fn release_taken_name(&self, inner: &mut crate::engine::Inner, returns: &Returns) {
        let names = inner.cameras().resumed_name();
        let taken = names.filter(|(picked, own)| returns.is_taken(picked, own));
        if let Some(own) = taken.map(|(_, own)| own.to_owned()) {
            self.end_picked_name(inner, &own);
        }
    }

    /// When a camera this stream lost returns on the number of another one it lost, the
    /// number is no longer the other one's: that one waits under its identity instead, and
    /// the layouts that name it follow. So each comes back as itself and in its own place,
    /// whether the other one does or not.
    pub(super) fn set_aside_taken(&self, inner: &mut crate::engine::Inner, returns: &mut Returns) {
        self.release_taken_name(inner, returns);
        let Some(session) = &inner.session else {
            return;
        };
        let mut taken = session.cameras.lost_cameras();
        let waiting = session.cameras.lost();
        taken.retain(|(id, _)| {
            let own = returns.place_of(id).filter(|own| own != id);
            own.is_some_and(|own| waiting.iter().any(|id| id == own))
        });
        for (id, _) in taken.iter().filter(|(_, own)| own.is_some()) {
            let session = inner.session.as_mut();
            let Some(session) = session.filter(|session| !session.picture.removals.holds(id))
            else {
                continue;
            };
            let Some(aside) = session.cameras.name_aside(id, &[]) else {
                continue;
            };
            session.rename_waiting(id, &aside);
            returns.rename(id, &aside);
            self.move_layout(inner, id, &aside);
            self.move_picks(inner, id, &aside);
        }
    }
}

/// Follow verified identity in live, accepted, recovery-only and queued settings.
fn stored_settings(
    inner: &mut crate::engine::Inner,
) -> impl Iterator<Item = &mut cerastream_ipc::messages::StartParams> {
    [
        inner.current_params.as_mut(),
        inner.intent.intended.as_mut(),
        inner.intent.trial.as_mut(),
        inner.intent.pending.as_mut().map(|r| &mut r.projection),
    ]
    .into_iter()
    .flatten()
}

impl CaptureRebindCtx {
    // A replacement may already occupy the old route. In that case A is
    // neither degraded nor a known route. Give only the uniquely identified
    // returning owner an independent slot in the ordinary rejoin scheduler.
    pub(super) fn reserve_returning_owner(
        &mut self,
        present: &[DiscoveredDevice],
        cameras: &mut StreamCameras,
        targets: &mut BTreeMap<String, CaptureLegTarget>,
        switch: &gst::Element,
    ) {
        let Some(template) = self.builds.values().next() else {
            return;
        };
        let build = template.leg_build();
        let Some(owner) = build.overrides.camera.as_ref() else {
            return;
        };
        let owned = |camera: &DiscoveredDevice| {
            crate::engine::capture::orientation::owns(&owner.id, &owner.identity, camera)
        };
        // A camera that was set aside waits under its identity.
        let mut lost = cameras.places().filter(|place| place.is_lost());
        if lost.any(|own| own.id() == owner.id || own.camera().is_some_and(owned)) {
            return;
        }
        drop(lost);
        let mut matches = present.iter().filter(|d| owned(d));
        let Some(device) = matches.next() else { return };
        if matches.next().is_some() || targets.contains_key(&device.id) {
            return;
        }
        let id = device.id.clone();
        let returning = template.with_selected(id.clone());
        self.builds.insert(id.clone(), returning);
        cameras.expect(device);
        targets.insert(id, CaptureLegTarget::Switch(switch.clone()));
    }
}

impl Session {
    /// The lost cameras that are back and can be tried by now. The operator's pick comes first: from
    /// black, the first one that opens goes on air, and the pick would have to wait behind a backup.
    pub(super) fn due_rejoins(
        &self,
        present: &[(String, Option<String>)],
        returns: &Returns,
        now: Instant,
    ) -> Vec<Rejoin> {
        let lane = |id: &str| self.rebind.as_ref()?.lanes.get(id);
        let mut rejoins = dedupe_rejoins(plan_rejoins(
            &self.cameras.lost(),
            present,
            |id| self.cameras.identity(id),
            |id, row| returns.is_another(id, row),
            |id| lane(id).is_none_or(|lane| lane.probe_due(now)),
        ));
        rejoins.sort_by_key(|rejoin| {
            let route = rejoin.cleared_degraded_id.as_ref();
            !self.cameras.is_pick(route.unwrap_or(&rejoin.present_id))
        });
        rejoins
    }

    /// Recompute capture from this attachment and the retained program settings.
    pub(super) fn rejoin_job(
        &self,
        route_id: &str,
        device: &DiscoveredDevice,
        build: &OwnedCaptureLegBuild,
        index: usize,
    ) -> Option<RebindJob> {
        let target = self.capture_targets.get(route_id)?;
        let inputs = self.native.inputs.for_rejoin();
        let job = |own: &CaptureLegBuild| {
            // plan_rejoins matched the route's current identity. A prior
            // occupant's orientation must not veto this camera's move.
            let (overrides, source_mode) = own.per_device(device);
            let overrides = &overrides;
            RebindJob {
                session_id: self.session_id.clone(),
                device: device.clone(),
                pipeline: self.pipeline.clone(),
                inputs: inputs.clone(),
                target: target.clone(),
                build: OwnedCaptureLegBuild::from_build(&CaptureLegBuild { overrides, ..*own }),
                stand_in: None,
                kept: None,
                source_mode,
                route_id: route_id.to_string(),
                index,
            }
        };
        let own = build.leg_build();
        // A converted stand-in does not inherit the serving camera's preset.
        let is_pick = own.selected == Some(route_id)
            || (!self.cameras.program_output && self.cameras.stands_in(route_id));
        let selected = is_pick.then_some(device.id.as_str()).or(own.selected);
        let own = CaptureLegBuild { selected, ..own };
        if self.cameras.program_output || self.leads_as_it_is(route_id, device) {
            return Some(job(&own.for_output(device, true)));
        }
        // It can lack what was set while it was away, or for the backup.
        let as_backup = CaptureLegBuild {
            selected: None,
            ..own
        };
        let stand_in = (is_pick && own.lacks_the_mode(device)).then(|| {
            let kept = Some(OwnedCaptureLegBuild::from_build(&as_backup));
            Box::new(RebindJob {
                kept,
                ..job(&as_backup)
            })
        });
        Some(RebindJob {
            stand_in,
            ..job(&own)
        })
    }

    /// The picture is black, and no lost camera can be tried now. Then each camera that is new to the
    /// stream gets a slot of its own in the ordinary rejoin scheduler: the first one that opens goes
    /// on air, and the lost ones keep their places. The answer is whether there is a new one.
    pub(super) fn reserve_stand_ins(
        &mut self,
        present: &[DiscoveredDevice],
        returns: &Returns,
    ) -> bool {
        if self.active != STANDBY_LEG_ID || !self.live_capture_ids().is_empty() {
            return false;
        }
        let (Some(ctx), Some(switch), None) = (&mut self.rebind, &self.switch, &self.composition)
        else {
            return false;
        };
        let Some(build) = ctx.builds.values().next().cloned() else {
            return false;
        };
        let is_new = |row: &&DiscoveredDevice| {
            returns.place_of(&row.id).is_none() && self.cameras.place(&row.id).is_none()
        };
        let new: Vec<_> = present.iter().filter(is_new).collect();
        for camera in &new {
            ctx.builds.insert(camera.id.clone(), build.clone());
            self.cameras.expect(camera);
            let target = CaptureLegTarget::Switch(switch.clone());
            self.capture_targets.insert(camera.id.clone(), target);
        }
        !new.is_empty()
    }
}

fn commit_attached(
    notices: &mut Vec<Event>,
    session: &mut Session,
    job: &RebindJob,
    leg: RealizedCaptureLeg,
    edits: &mut CameraEdits,
) -> Result<(), RealizedCaptureLeg> {
    match prepare_switch(session, job) {
        Ok(switch) => session.switch_engine = switch,
        Err(error) => {
            cerastream_core::jlog!(
                Error,
                "capture rebind FSM refused '{}': {error}",
                job.device.id
            );
            if let Some(ctx) = session.rebind.as_mut() {
                let now = ctx.now();
                ctx.lanes
                    .entry(job.route_id.clone())
                    .or_default()
                    .on_failed_probe(now);
            }
            return Err(leg);
        }
    }
    record_attached(notices, session, job, leg, edits);
    Ok(())
}

pub(super) fn prepare_switch(
    session: &Session,
    job: &RebindJob,
) -> Result<cerastream_core::switching::SwitchEngine, cerastream_core::switching::SwitchError> {
    let mut switch = session.switch_engine.clone();
    if switch.state(&job.device.id).is_some() {
        switch.source_reattached(&job.device.id)?;
    } else {
        switch.add_source(&job.device.id)?;
    }
    switch.pre_rolled(&job.device.id)?;
    Ok(switch)
}

pub(super) fn record_attached(
    notices: &mut Vec<Event>,
    session: &mut Session,
    job: &RebindJob,
    leg: RealizedCaptureLeg,
    edits: &mut CameraEdits,
) {
    let held_device = session.rebind.as_mut().and_then(|ctx| {
        ctx.codecs.remove(&job.route_id);
        track_camera(&mut ctx.codecs, &job.build.leg_build(), &job.device)
    });
    session.legs.push(Leg {
        id: job.device.id.clone(),
        sink_pad: leg.sink_pad,
        elements: leg.elements,
        is_capture: true,
        held_device,
        source_mode: job.source_mode,
    });
    session
        .capture_targets
        .insert(job.device.id.clone(), job.target.clone());
    let stood_in = !session.cameras.program_output && session.cameras.stands_in(&job.route_id);
    let as_it_is = session.leads_as_it_is(&job.route_id, &job.device);
    session.cameras.opened(&job.route_id, &job.device);
    if job.kept.is_some() {
        session.cameras.set_stands_in(&job.device.id);
    }
    if let Some(ctx) = session.rebind.as_mut() {
        ctx.capture_keys.remove(&job.route_id);
        ctx.capture_keys.insert(
            job.device.id.clone(),
            crate::engine::capture::orientation::identity(&job.device),
        );
        let now = ctx.now();
        ctx.committed_at.insert(job.device.id.clone(), now);
        if job.route_id == job.device.id {
            ctx.lanes.entry(job.device.id.clone()).or_default().reset();
            ctx.capture_causes.remove(&job.device.id);
        } else {
            // Renumber the route, not the tuple projected for this particular open.
            let route = match job.target {
                _ if session.cameras.program_output || as_it_is => {
                    let mut route = ctx.snapshot_build(&job.route_id);
                    if let Some(own) = &mut route {
                        if own.leg_build().selected == Some(job.route_id.as_str()) {
                            own.select(job.device.id.clone());
                        }
                    }
                    route
                }
                CaptureLegTarget::Compositor {
                    pad_index: crate::engine::composition::SECONDARY_PAD_INDEX,
                    ..
                } => ctx.snapshot_build(&job.route_id),
                _ => None,
            };
            ctx.replace_route(
                &job.route_id,
                &job.device,
                route.unwrap_or_else(|| job.build.clone()),
            );
            session.capture_targets.remove(&job.route_id);
            // Legal only in this branch: a same-id return needs the `Lost`
            // entry teardown leaves behind, and this route has moved to a
            // different id.
            if let Err(error) = session.switch_engine.remove_source(&job.route_id) {
                cerastream_core::jlog!(
                    Error,
                    "capture rebind kept '{}' in the switch engine: {error}",
                    job.route_id
                );
            }
        }
        let own = job.kept.as_ref().or(stood_in.then_some(&job.build));
        if let Some(own) = own {
            ctx.builds.insert(job.device.id.clone(), own.clone());
        }
    }
    session.resume_composition(&job.route_id, edits);
    notices.push(capture_rejoined_notice(&job.device.id));
    // Standby exit is the ONE re-promotion case with no dwell (Todo 7): a
    // real camera returning while the program is on the passive standby leg
    // re-promotes IMMEDIATELY, unlike the general re-promotion dwell todo 8
    // adds elsewhere. Reuses the EXISTING promoted notice — never a second
    // notice type — naming whichever leg the ranked selector actually chose,
    // which need not be this rejoin's own device if a higher-ranked backup
    // also rejoined earlier this tick.
    if session.active == STANDBY_LEG_ID {
        session.plan_failover(edits);
        if session.active != STANDBY_LEG_ID {
            let promoted = session.active.clone();
            notices.push(capture_promoted_notice(&promoted));
        }
    } else if session.maybe_promote_operator_active(
        &job.device,
        session
            .rebind
            .as_ref()
            .map(CaptureRebindCtx::now)
            .unwrap_or_else(Instant::now),
        edits,
    ) {
        notices.push(capture_promoted_notice(&job.device.id));
    }
}

/// One returned device's rebind, hoisted out of the engine mutex.
///
/// Everything the probe and the realize need is copied in, so the slow work
/// borrows nothing from `Inner`. `session_id` is the generation that makes the
/// commit checkable: it changes on every `start`, so an answer produced for a
/// session that has since been stopped or replaced is recognisably stale.
pub(super) struct RebindJob {
    pub(super) session_id: String,
    pub(super) device: DiscoveredDevice,
    pub(super) pipeline: gst::Pipeline,
    pub(super) target: CaptureLegTarget,
    pub(super) build: OwnedCaptureLegBuild,
    /// The picked camera lists no such mode. If it refuses, it still works, and opens like a backup.
    pub(super) stand_in: Option<Box<RebindJob>>,
    /// Only for a `stand_in`: the settings of the stream, which its route keeps. By its next return
    /// the camera can have what is set.
    pub(super) kept: Option<OwnedCaptureLegBuild>,
    pub(super) source_mode: Option<crate::engine::capture::source_mode::SourceMode>,
    pub(super) route_id: String,
    pub(super) index: usize,
    pub(super) inputs: InputSlot,
}

impl RebindJob {
    /// Whether the live stream still waits for this rejoin.
    ///
    /// A change in flight may still move this route's rectangle or opacity, and one that
    /// changed either since the plan leaves the attached pad stale: the next tick attaches
    /// again with the current target. A change can also give the place to another camera.
    pub(super) fn wanted(&self, inner: &crate::engine::Inner) -> bool {
        !inner.operator_stop_matched()
            && !inner.change_in_flight
            && inner.session.as_ref().is_some_and(|session| {
                session.session_id == self.session_id
                    && session.cameras.is_lost(&self.route_id)
                    && session.capture_targets.get(&self.route_id) == Some(&self.target)
            })
    }

    fn unless_picked<T>(&self, step: T) -> Result<T, EngineError> {
        if self.inputs.picked() {
            return Err(EngineError::StartCancelled);
        }
        Ok(step)
    }

    /// Whether the opened camera sends a picture in time. An error once a pick wants the slot.
    fn shows_picture(&self, picture: &std::sync::mpsc::Receiver<()>) -> Result<bool, EngineError> {
        let end = Instant::now() + REBIND_PROBE_TIMEOUT;
        loop {
            self.unless_picked(())?;
            let left = end.saturating_duration_since(Instant::now());
            match picture.recv_timeout(left.min(SLICE)) {
                Ok(()) => return Ok(true),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => {}
                Err(_) => return Ok(false),
            }
        }
    }
}

/// Undo a leg realized for a session that is no longer live: back to NULL, its
/// switch pad released, out of the pipeline. Without this a stale probe would
/// leave orphaned elements running inside a graph nobody is reading.
fn discard_realized_leg(job: &RebindJob, leg: Option<RealizedCaptureLeg>, kept: &CaptureRelease) {
    let Some(leg) = leg else {
        return;
    };
    if let Some(peer) = leg.sink_pad.peer() {
        let _ = peer.unlink(&leg.sink_pad);
    }
    job.target.release_pad(&leg.sink_pad);
    let identity = cerastream_core::sources::stable_identity(&job.device);
    for element in &leg.elements {
        if !kept.close(element) {
            kept.identify(element, &identity);
        }
        let _ = job.pipeline.remove(element);
    }
}
