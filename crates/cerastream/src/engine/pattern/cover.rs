//! What the program shows when its input falls silent while a test picture starts.
//!
//! A silent camera is lost for want of a signal, as at a launch: the best other camera takes
//! over, else black, and its rejoin brings it back. A network input has no such rules, so
//! black covers it until it plays again.
use crate::engine::{
    capture_rebind::{idle, CameraEdits},
    capture_resilience::capture_promoted_notice,
    launch_watch, EngineError, Session, STANDBY_LEG_ID,
};
use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longer than the gap between two pictures of a slow camera, and than a test picture
/// normally takes to start.
const SILENT_AFTER: Duration = Duration::from_millis(500);

/// The input black stands in for, and the pictures it delivers meanwhile.
pub(in crate::engine) struct Covered {
    id: String,
    pad: gst::Pad,
    pictures: Arc<Mutex<launch_watch::Progress>>,
    probe: Option<gst::PadProbeId>,
}

impl Covered {
    fn watch(id: &str, pad: &gst::Pad) -> Self {
        let pictures = Arc::new(Mutex::new(launch_watch::Progress::default()));
        let seen = Arc::clone(&pictures);
        let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some((time, window)) = info.buffer().and_then(|b| launch_watch::timing(pad, b)) {
                seen.lock().note(time, Instant::now(), window);
            }
            gst::PadProbeReturn::Ok
        });
        Self {
            id: id.to_owned(),
            pad: pad.clone(),
            pictures,
            probe,
        }
    }
}

impl Drop for Covered {
    fn drop(&mut self) {
        if let Some(probe) = self.probe.take() {
            self.pad.remove_probe(probe);
        }
    }
}

impl Session {
    /// The input on air, once a test picture has been awaited this long without a frame from
    /// it. An SRT input has a loss rule of its own. A push still under way is not silence:
    /// the output behind the switch may be blocked, and the input healthy.
    fn silent_input(&self, now: Instant) -> Option<&gst::Pad> {
        let awaited = self
            .picture
            .patterns
            .iter()
            .find_map(|p| p.awaited_since())?;
        if self.srt.is_some() || self.active == STANDBY_LEG_ID {
            return None;
        }
        let failover = self.automatic_failover.as_ref();
        let since = [
            self.metrics.lock().last_buffer,
            failover
                .filter(|to| to.input_id == self.active)
                .map(|to| to.since),
        ];
        let since = since.into_iter().flatten().fold(awaited, Instant::max);
        let pad = self.leg_pad(&self.active)?;
        (now.saturating_duration_since(since) > SILENT_AFTER && idle(pad)).then_some(pad)
    }

    pub(in crate::engine) fn lose_silent_camera(
        &mut self,
        now: Instant,
        edits: &mut CameraEdits,
    ) -> Option<Event> {
        self.silent_input(now)?;
        let id = self.active.clone();
        let camera = self.legs.iter().any(|leg| leg.is_capture && leg.id == id);
        camera.then(|| {
            let spare = self.other_camera();
            self.lose_signal(&id, spare, edits)
        })
    }

    /// Black while an input without camera rules is silent, and that input once it plays.
    pub(in crate::engine) fn cover_silence(&mut self, now: Instant) -> Option<Event> {
        if self.picture.covered.is_some() {
            return self.uncover(now);
        }
        let covered = Covered::watch(&self.active, self.silent_input(now)?);
        let reason = format!(
            "input '{}' has no video; streaming standby until it plays again",
            covered.id
        );
        if let Err(error) = self.stand_by() {
            cerastream_core::jlog!(Error, "{reason}: black was refused: {error}");
            return None;
        }
        self.picture.covered = Some(covered);
        Some(Event::Error {
            seq: 0,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some(reason),
            selected: false,
            capture_cause: None,
        })
    }

    /// The input black stands in for now, as long as it is there to play again.
    pub(in crate::engine) fn covered(&self) -> Option<&Covered> {
        let covered = self.picture.covered.as_ref()?;
        let attached = self.leg_pad(&covered.id) == Some(&covered.pad);
        (self.active == STANDBY_LEG_ID && attached).then_some(covered)
    }

    fn uncover(&mut self, now: Instant) -> Option<Event> {
        let Some(covered) = self.covered() else {
            self.picture.covered = None;
            return None;
        };
        if !covered.pictures.lock().fresh(now) {
            return None;
        }
        let id = covered.id.clone();
        self.picture.covered = None;
        if let Err(error) = self.show(&id) {
            cerastream_core::jlog!(Error, "input '{id}' plays again but was refused: {error}");
            return None;
        }
        self.leave_standby();
        Some(capture_promoted_notice(&id))
    }

    pub(in crate::engine) fn stand_by(&mut self) -> Result<(), EngineError> {
        self.show(STANDBY_LEG_ID)?;
        self.record_standby();
        Ok(())
    }
}
