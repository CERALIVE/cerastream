//! Legacy partial-Start unwind, before a graph has reached `Inner.session`.

use super::*;

const STAGE: &str = "legacy-launch-unwind";

impl Engine {
    /// Called while the failing Start still owns lifecycle. A completed
    /// unwind leaves the final custody decision to `fail_launch`; a blocked
    /// unwind keeps the graph and never tries NULL in parallel.
    pub(in crate::engine) async fn unwind_legacy_start(
        &self,
        mut session: Session,
    ) -> Option<Session> {
        self.inner.lock().assembling = None;
        let pipeline = session.pipeline.clone();
        super::super::network::stop_redials(&pipeline);
        let transport = Arc::clone(&session.transport);
        let router = session.allocation_router.take();
        let deadline = SessionRetirement::native_deadline(&self.runner);
        let unwind = native::Job::start(STAGE, move || {
            if let Some(router) = router {
                router.close();
            }
            if !super::super::teardown::verified_null(&pipeline) {
                return Err(RetirementFailure::NullUnconfirmed);
            }
            transport.stop();
            Ok(Settled::Released)
        });
        let (running, failure) = match unwind.by(deadline).await {
            Ok(Ok(_)) => return Some(session),
            Ok(Err(failure)) => (None, failure),
            Err(running) => (Some(running), RetirementFailure::Overdue { stage: STAGE }),
        };
        #[cfg(test)]
        self.runner.seams.failed_start_between();
        let mut inner = self.inner.lock();
        inner.current_params = None;
        inner.rebuild_cancel = None;
        // An unwind that still verifies NULL leaves an ordinary release to finish.
        let unwound = move || running.is_some_and(|unwind| unwind.wait().is_ok());
        self.install_retirement_after(&mut inner, session, ReleaseAudio::RestoreBackend, unwound);
        if let Some(slot) = &mut inner.retiring {
            slot.fail(failure);
        }
        self.project(&mut inner, StreamState::Stopping, Step::Ending);
        self.end_current(&mut inner, None);
        self.reap_session_retirement(&mut inner);
        None
    }
}
