use crate::engine::{launch_watch::Selection, Session};
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;

impl Session {
    /// Put the test picture this graph launches with on air. [`Session::arm_picture`] left
    /// black there: a new graph has no previous picture. The proof of the program starts
    /// again at the cut, so black proves nothing for the picture.
    ///
    /// When it does not start, the program goes on in black with a notice, whoever asked for
    /// it. Only a settings change still has its working stream to go back to (`refusable`).
    pub(in crate::engine) async fn start_pattern(
        &mut self,
        refusable: bool,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<Event>, EngineError> {
        let Some(pattern) = self.pattern(&self.active) else {
            return Ok(None);
        };
        let ticket = pattern.start(self.native.steps());
        let check = || {
            if cancelled() {
                Err(EngineError::StartCancelled)
            } else {
                Ok(())
            }
        };
        let ready = ticket.wait(check).await;
        check()?;
        if let Err(error) = ready {
            if refusable {
                return Err(error);
            }
            cerastream_core::jlog!(Error, "{error}; the stream stays on black");
            self.stand_by()?;
            return Ok(Some(Event::Error {
                seq: 0,
                code: ProcessErrorCode::CaptureVideoError,
                source: ProcessErrorSource::Engine,
                reason: Some(format!("{error}; the stream stays on black")),
                selected: false,
                capture_cause: None,
            }));
        }
        let switch = self.switch.as_ref().ok_or(EngineError::NotStreaming)?;
        Selection::begin(switch, &pattern.pad)?.apply()?;
        ticket.commit();
        Ok(None)
    }
}
