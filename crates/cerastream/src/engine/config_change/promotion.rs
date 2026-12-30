use super::*;
use crate::engine::change_policy::KnownGoodTarget;
use cerastream_ipc::messages::VideoPassthrough;
use gstreamer::prelude::ElementExt;

impl Session {
    pub(in crate::engine) fn preset_owner(&self) -> Option<String> {
        self.rebind
            .as_ref()?
            .builds
            .get(&self.active)?
            .leg_build()
            .selected
            .map(str::to_owned)
    }

    /// The camera a stream with `params` goes back to after a refused change: the one on air.
    /// Passthrough has one camera, so a backup that is on air for it is none to go back to.
    pub(super) fn goes_back_to(&self, params: &StartParams) -> &str {
        let passes = params.video_passthrough == Some(VideoPassthrough::On);
        let home = self.cameras.home_id().filter(|_| passes);
        home.unwrap_or(&self.active)
    }

    fn eligible(&self) -> bool {
        if self.rebind.is_some() || self.srt.is_some() {
            return self.legs.iter().any(|leg| {
                leg.id == self.active
                    && (leg.is_capture || self.srt.as_ref().is_some_and(|srt| srt.id() == leg.id))
            });
        }
        self.active != crate::engine::STANDBY_LEG_ID
    }
}

/// Apply holds lifecycle throughout the launch, so no fresh Start can own picks.
pub(super) struct PrimaryPin<'a>(&'a Engine);

impl Drop for PrimaryPin<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().start_picks.clear();
    }
}

impl Engine {
    /// Undo the setting, not the verified return of the camera it was for.
    /// Change only this launch recipe. The cover stays proven until the gate.
    pub(super) fn restore_named_primary(
        &self,
        inner: &mut Inner,
        good: &mut KnownGoodTarget,
        named: Option<DiscoveredDevice>,
    ) -> Option<PrimaryPin<'_>> {
        let camera = named?;
        let intended = inner.intent.intended.as_ref()?;
        if inner.intent.unconfirmed
            || !inner.restores_passthrough_cover(&good.params)
            || !inner.rebuild.cameras.is_pick(&camera.id)
            || !inner.start_picks.is_empty()
            || !inner
                .rebuild_cameras
                .iter()
                .any(|row| row.id == camera.id && row.usb_attachment == camera.usb_attachment)
            || intended.video_passthrough != Some(VideoPassthrough::On)
            || intended
                .input_id
                .as_ref()
                .is_some_and(|id| *id != camera.id)
        {
            return None;
        }
        good.params.input_id = Some(camera.id.clone());
        good.params.video_passthrough = intended.video_passthrough;
        good.mode_owner.clone_from(&good.params.input_id);
        good.input_identity = usb_identity_of(&camera);
        // Exclude a new occupant during handoff. Unlike a fresh Start, loss
        // must still reach the live fallback, not fail admission.
        inner.start_picks.push(crate::engine::lifecycle::Pick {
            row: camera,
            listed: false,
            closed: false,
        });
        Some(PrimaryPin(self))
    }
}

impl KnownGoodTarget {
    pub(super) fn witness(&mut self, session: &Session) {
        if session.goes_back_to(&self.params) != session.active {
            return;
        }
        if session.rebind.is_some()
            && session.switch.is_some()
            && session.active != crate::engine::STANDBY_LEG_ID
        {
            // A switching graph can prove a survivor, not a two-camera layout.
            self.params.composition = None;
            self.mode_owner = session.preset_owner().or_else(|| self.mode_owner.clone());
            if self.params.input_id.as_ref() != Some(&session.active) {
                self.input_identity = session
                    .held_devices()
                    .iter()
                    .find(|d| d.id == session.active)
                    .and_then(usb_identity_of);
            }
            self.params.input_id = Some(session.active.clone());
        }
    }
}

impl Engine {
    /// Recheck the attachment after the refused graph has released its cameras.
    pub(super) fn returning_primary(&self, pick: &NamedPrimary) -> Option<DiscoveredDevice> {
        self.start_cameras(None).into_iter().find(|row| {
            row.id == pick.id
                && row.usb_attachment.as_ref() == Some(&pick.unit)
                && !crate::engine::held_devices::attachment_moved(row)
        })
    }

    pub(super) fn confirm_restored_picture(&self, inner: &Inner, good: &KnownGoodTarget) {
        let mut restored = good.clone();
        if let Some(session) = inner.session.as_ref() {
            if session.active == crate::engine::STANDBY_LEG_ID {
                return;
            }
            if !session.is_passthrough()
                && (inner.rebuild.suspends_passthrough || inner.suspended_pick().is_some())
            {
                restored.params.video_passthrough = Some(VideoPassthrough::Off);
            }
            restored.witness(session);
        }
        self.known_good.lock().confirm(restored);
    }

    /// Prove the working camera, not the layout or passthrough it covers.
    pub(in crate::engine) fn propose_camera_recovery(&self, inner: &Inner) {
        if inner.intent.unconfirmed {
            return;
        }
        let Some(params) = inner.current_params.as_ref() else {
            return;
        };
        if params.composition.is_none()
            && !inner.restores_layout_stand_in(params)
            && !inner.restores_passthrough_cover(params)
            && !inner.session.as_ref().is_some_and(Session::is_passthrough)
        {
            return;
        }
        let mut good = self.known_good.lock();
        if !inner.session.as_ref().is_some_and(Session::eligible)
            && good.confirmed_target().is_some()
        {
            return;
        }
        good.propose_target(KnownGoodTarget {
            mode_owner: inner.session.as_ref().and_then(Session::preset_owner),
            params: params.clone(),
            input_identity: None,
            bound_audio: inner.intent.bound_audio.clone(),
        });
    }

    pub(super) async fn require_layout_rollback(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<(), EngineError> {
        // A camera can leave standby just before Apply. Its pad has caps
        // before its pictures reach the mux. Keep the graph until they do.
        let due = Instant::now() + deadlines.gate();
        let order = self.inner.lock().intent.camera_order;
        loop {
            self.confirm_live_candidate();
            {
                let inner = self.inner.lock();
                if inner.stop_cuts_in(super::super::authority::CutIn::Apply)
                    || inner.intent.camera_order != order
                {
                    return Err(EngineError::NotStreaming);
                }
                let cut = inner.session.as_ref().is_some_and(|s| {
                    let state = s.picture.graph.state.lock();
                    state.layout_revision.is_some_and(|r| r != state.revision)
                });
                let good = self.known_good.lock();
                if !cut && !good.has_candidate() && good.confirmed_target().is_some() {
                    break;
                }
                if !cut
                    || !inner.covering_layout()
                    || !inner.session.as_ref().is_some_and(Session::eligible)
                    || Instant::now() >= due
                {
                    return Err(EngineError::ParamsInvalid(REASON_NO_KNOWN_GOOD.into()));
                }
            }
            tokio::time::sleep_until(due.min(Instant::now() + GATE_POLL)).await;
        }
        #[cfg(test)]
        self.pause_at_rollback_proof().await;
        Ok(())
    }

    /// Let Start return without waiting for the rollback proof. Apply checks
    /// the same candidate itself if it owns the lifecycle before this tick.
    pub fn known_good_tick(&self) {
        let Some(_lifecycle) = self.lifecycle.try_lock_quiet() else {
            return;
        };
        self.confirm_live_candidate();
    }

    #[cfg(test)]
    async fn pause_at_rollback_proof(&self) {
        let barrier = self.rollback_proof_barrier.lock().take();
        if let Some((entered, resume)) = barrier {
            entered.send(()).expect("rollback proof observer");
            resume.await.expect("resume rollback proof");
        }
    }

    pub(super) async fn require_camera_rollback(
        &self,
        deadlines: ChangeDeadlines,
    ) -> Result<(), EngineError> {
        let due = Instant::now() + deadlines.gate();
        loop {
            self.confirm_live_candidate();
            #[cfg(test)]
            self.pause_at_rollback_proof().await;
            if self.known_good.lock().confirmed_target().is_some() {
                return Ok(());
            }
            {
                let inner = self.inner.lock();
                if inner.operator_stop_matched() {
                    return Err(EngineError::NotStreaming);
                }
                if !inner.intent.unconfirmed
                    && inner.session.as_ref().is_some_and(|s| {
                        s.eligible()
                            && s.gate_sample().satisfied()
                            && s.picture.proved(&s.picture.graph.state.lock())
                    })
                {
                    // An automatic replacement can prove its own rollback route
                    // without becoming the operator's known-good settings.
                    return Ok(());
                }
            }
            if Instant::now() >= due {
                return Err(EngineError::ParamsInvalid(REASON_NO_KNOWN_GOOD.into()));
            }
            tokio::time::sleep_until(due.min(Instant::now() + GATE_POLL)).await;
        }
    }

    pub(in crate::engine) fn confirm_live_candidate(&self) {
        let (owner, active, order, revision, bus, mut selected) = {
            let inner = self.inner.lock();
            let Some(s) = inner.session.as_ref() else {
                return;
            };
            if inner.operator_stop_matched() {
                return;
            }
            let (revision, layout) = {
                let state = s.picture.graph.state.lock();
                (state.revision, state.layout_revision)
            };
            if !s.eligible() || layout.is_some() && !inner.covering_layout() {
                return;
            }
            if layout.is_some_and(|saved| saved != revision) {
                self.propose_camera_recovery(&inner);
            }
            let Some(candidate) = self.known_good.lock().candidate() else {
                return;
            };
            (
                s.picture.graph.clone(),
                s.active.clone(),
                inner.intent.camera_order,
                revision,
                s.pipeline.bus(),
                candidate.params,
            )
        };
        // The rebind tick is fenced during Apply. A destructive read without
        // dispatch would strand an inactive loss until the proof timed out.
        if let Some(bus) = bus {
            let router = crate::engine::capture_rebind::bus_error::CaptureErrorRouter::new(
                Arc::clone(&self.inner),
                bus,
            )
            .with_kept(Arc::clone(&self.kept_capture));
            for notice in router.dispatch_losses() {
                self.publish(notice);
            }
        }
        if selected.composition.is_none() {
            selected.input_id = Some(active.clone());
        }
        let identity = self.capture_input_identity(&selected);
        let inner = self.inner.lock();
        let Some(s) = inner.session.as_ref() else {
            return;
        };
        if inner.operator_stop_matched()
            || inner.intent.camera_order != order
            || s.active != active
            || !Arc::ptr_eq(&owner, &s.picture.graph)
            || !s.gate_sample().satisfied()
        {
            return;
        }
        // A secondary swap can commit while the identity lookup runs unlocked.
        let Some(mut candidate) = self.known_good.lock().candidate() else {
            return;
        };
        candidate.witness(s);
        candidate.input_identity = identity;
        if let Some(running) = inner.current_params.as_ref() {
            crate::engine::intent::copy_live_controls(running, &mut candidate.params);
        }
        s.remember_running_cameras(&mut candidate.params);
        {
            let mut proof = owner.state.lock();
            if proof.revision != revision || !s.picture.proved(&proof) {
                return;
            }
            if proof.layout_revision.is_some() {
                proof.layout_revision = Some(revision);
            } else {
                owner.finish();
            }
        }
        self.known_good.lock().confirm(candidate);
    }
}
