//! Legacy partial-Start unwind, before a graph has reached `Inner.session`.

use super::*;

impl Engine {
    /// Called while the failing Start still owns lifecycle. A completed
    /// unwind leaves the final custody decision to `fail_launch`; a blocked
    /// unwind keeps the graph and never tries NULL in parallel.
    pub(in crate::engine) async fn unwind_legacy_start(
        &self,
        mut session: Session,
    ) -> Option<Session> {
        self.inner.lock().assembling = None;
        let deadline = Instant::now() + self.change_deadlines.lock().teardown();
        let mut slot = SessionRetirement::new(false, deadline, &self.runner);
        let pipeline = session.pipeline.clone();
        let transport = Arc::clone(&session.transport);
        let router = session.allocation_router.take();
        let result = native::run(slot.native_deadline, "legacy-launch-unwind", move || {
            if let Some(router) = router {
                router.close();
            }
            if !super::super::teardown::verified_null(&pipeline) {
                return Err(RetirementFailure::NullUnconfirmed);
            }
            transport.stop();
            Ok(Settled::Released)
        })
        .await;
        if let Err(failure) = result {
            #[cfg(test)]
            self.runner.seams.failed_start_between();
            let mut inner = self.inner.lock();
            inner.current_params = None;
            inner.rebuild_cancel = None;
            slot.media = Some(super::super::authority::StopMedia::from_session(&session));
            slot._unconfirmed_launch = Some(Box::new(session));
            slot.fail(failure);
            inner.retiring = Some(slot);
            self.project(&mut inner, StreamState::Stopping, Step::Ending);
            self.end_current(&mut inner, None);
            self.reap_session_retirement(&mut inner);
            return None;
        }
        Some(session)
    }
}
