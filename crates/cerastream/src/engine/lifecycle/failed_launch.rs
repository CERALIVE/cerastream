//! Failed launches: verified custody of a failed graph, and one finish decision
//! per launch kind.

use super::*;
use crate::engine::meter_bridge;
use crate::engine::retirement::ReleaseAudio;

impl Engine {
    /// A failed PAUSED transition alone is not evidence of a lost camera.
    /// Check the selected source before handing the graph to retirement.
    pub(super) fn playback_error(
        &self,
        session: &Session,
        error: EngineError,
        cancelled: bool,
    ) -> EngineError {
        let original = error.rpc_code();
        let inner = self.inner.lock();
        let resuming = inner.capture_transition.is_some() && session.composition.is_some();
        let retry = inner.rebuild.restoring && !inner.rebuild.device_free;
        drop(inner);
        let mapped = if !cancelled && (retry || resuming) {
            session
                .rollback_camera_error()
                .or_else(|| blocking_launch_work(true, || session.moved_passthrough()))
                .unwrap_or(error)
        } else {
            error
        };
        if let Some(t) = &session.picture.graph.state.lock().trace {
            let eligible =
                retry && !cancelled && matches!(mapped, EngineError::CaptureUnavailable { .. });
            cerastream_core::jlog!(Info, "launch.stage {t} stage=playback_error original={original:?} remapped={:?} capture_retry={eligible} cancelled={cancelled}", mapped.rpc_code());
        }
        mapped
    }

    /// A failed launch's graph goes to verified custody. Whether the identity
    /// ends is decided in the section that installs it.
    pub(super) fn retire_failed_start(&self, session: Session, launch: Launch) {
        let mut inner = self.inner.lock();
        self.retire_failed_start_locked(&mut inner, session, launch);
    }

    fn retire_failed_start_locked(&self, inner: &mut Inner, session: Session, launch: Launch) {
        if !launch.owns_identity() && inner.rebuild.link.is_some() {
            session.egress.ring.discard_preroll();
        }
        self.install_retirement(inner, session, release_audio(launch));
        self.end_failed_launch(inner, launch);
    }

    /// A launch failure with a built graph: verified custody for a rebuild, a
    /// scoped launch or a verified capture. An initial legacy launch unwinds as
    /// before, and `fail_launch` decides its custody before anything is handed back.
    pub(super) async fn fail_built(
        &self,
        err: EngineError,
        session: Session,
        launch: Launch,
    ) -> EngineError {
        let unverified = {
            let inner = self.inner.lock();
            launch.owns_identity() && inner.attempt_owner.is_none() && session.mic_release.is_none()
        };
        if !unverified {
            self.retire_failed_start(session, launch);
            return err;
        }
        let Some(session) = self.unwind_legacy_start(session).await else {
            return err;
        };
        self.fail_launch(err, Some(session), launch)
    }

    /// A failed launch's exit with no custody yet: `built` is an initial legacy
    /// graph that unwound on its own, or none. A Stop accepted until the section
    /// that ends the identity gets verified custody of `built`, and the idle
    /// preview rearms only after that section, never ahead of the custody.
    pub(super) fn fail_launch(
        &self,
        err: EngineError,
        mut built: Option<Session>,
        launch: Launch,
    ) -> EngineError {
        let mut inner = self.inner.lock();
        let stopped = inner.stop_cuts_in(launch.cut_in());
        if let Some(session) = built.take_if(|_| stopped) {
            drop(inner);
            // An accepted Stop stays accepted: verified custody, then reply.
            self.retire_failed_start(session, launch);
            return err;
        }
        if stopped {
            self.leave_to_stop(&mut inner);
            return EngineError::StartCancelled;
        }
        inner.assembling = None;
        inner.rebuild_cancel = None;
        if !launch.owns_identity() {
            // Terminal retirement or the replacement launch owns handback.
            self.project(&mut inner, StreamState::Idle, Step::Path(launch.cut_in()));
            return err;
        }
        drop(inner);
        if !self.return_failed_meter(built.is_some()) {
            // The slot owns the meter wait, preview and latest backend restore.
            // Keep even an unwound graph in custody until its release is proved.
            let mut inner = self.inner.lock();
            if let Some(session) = built {
                self.install_retirement(&mut inner, session, ReleaseAudio::RestoreBackend);
            }
            self.transfer_graphless(&mut inner);
            return err;
        }
        #[cfg(test)]
        self.runner.seams.failed_start_between();
        let mut inner = self.restore_until_stable("after failed start");
        // A Stop accepted since the first section gets the same custody; its
        // handback rearms the idle preview once the release is proved.
        if let Some(session) = built.take_if(|_| inner.stop_cuts_in(launch.cut_in())) {
            self.retire_failed_start_locked(&mut inner, session, launch);
            return err;
        }
        // The end derives its state in this section. A Stop accepted since the
        // first section moves the identity into the slot that proves its release
        // (`end_current`); that slot's handback rearms the idle preview.
        let state = self.project(&mut inner, StreamState::Idle, Step::Ending);
        let edge = Self::state_edge(&inner, state);
        self.end_current(&mut inner, Some(edge));
        let handed_back = inner.retiring.is_some();
        drop(inner);
        // Re-arm the idle preview if a consumer is still connected, mirroring the
        // stop teardown. Nothing verified that the failed graph released its
        // devices, so this waits until no Stop can claim it.
        if !handed_back {
            self.rearm_preview_after_reply();
        }
        err
    }

    /// Backend preparation may already have spent its whole budget waiting for
    /// this mutex. Only a built graph gets a bounded synchronous handback.
    fn return_failed_meter(&self, built: bool) -> bool {
        #[cfg(test)]
        meter_bridge::seam::entering(&self.audio_meter);
        meter_bridge::off_worker(|| {
            let meter = if built {
                self.audio_meter
                    .try_lock_for(cerastream_core::sources::INITIAL_ENUMERATION_BOUND)
            } else {
                self.audio_meter.try_lock()
            };
            let Some(mut meter) = meter else {
                return false;
            };
            meter_bridge::confirmed(&mut meter, &self.bus, false);
            true
        })
    }

    /// Opening the preview's camera can take 1.5 s, and the refusal has a deadline.
    /// The reopen queues for lifecycle behind the Start that failed, so the next
    /// Start finds that camera open or untouched, never halfway.
    fn rearm_preview_after_reply(&self) {
        self.preview_leg.end_session();
        let Ok(permit) = self.lifecycle_jobs.admit() else {
            return; // shutting down
        };
        let lifecycle = Arc::clone(&self.lifecycle);
        let preview = Arc::downgrade(&self.preview_leg);
        tokio::spawn(async move {
            let _permit = permit;
            let _lifecycle = lifecycle.lock().await;
            let Some(preview) = preview.upgrade() else {
                return;
            };
            if let Err(error) = tokio::task::spawn_blocking(move || preview.rearm_idle()).await {
                cerastream_core::jlog!(Error, "idle preview rearm failed: {error}");
            }
        });
    }

    /// A failed launch's graph is in its slot. A rebuild's identity stays with the
    /// change that owns it, projected for that change's path; a fresh launch's
    /// identity moves into the slot, projected Stopping, never Idle, while an
    /// accepted Stop awaits its release.
    fn end_failed_launch(&self, inner: &mut Inner, launch: Launch) {
        // The launch is over: its token must not be cancelled by a later Stop.
        inner.rebuild_cancel = None;
        if !launch.owns_identity() {
            self.project(inner, StreamState::Idle, Step::Path(launch.cut_in()));
            return;
        }
        let state = self.project(inner, StreamState::Idle, Step::Ending);
        let edge = (state == StreamState::Idle).then(|| Self::state_edge(inner, state));
        self.end_current(inner, edge);
    }

    pub(in crate::engine) fn retire_failed_capture(
        &self,
        release: Arc<crate::engine::mic_routes::CaptureRelease>,
        launch: Launch,
    ) {
        let mut inner = self.inner.lock();
        self.install_capture_retirement(&mut inner, release, release_audio(launch));
        self.end_failed_launch(&mut inner, launch);
    }
}

fn release_audio(launch: Launch) -> ReleaseAudio {
    if launch.owns_identity() {
        ReleaseAudio::RestoreBackend
    } else {
        ReleaseAudio::KeepBackend
    }
}
