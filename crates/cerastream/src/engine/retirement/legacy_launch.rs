//! Legacy partial-Start unwind, before a graph has reached `Inner.session`.

use gstreamer as gst;
use gstreamer::prelude::*;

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
            // Return of the legacy unwind, not proof that the graph reached NULL.
            let _ = pipeline.set_state(gst::State::Null);
            transport.stop();
            Ok(None)
        })
        .await;
        if let Err(failure) = result {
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
