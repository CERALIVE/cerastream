//! Black in place of an input that fell silent while a test picture starts.
//!
//! A lost camera leaves the graph and its rejoin brings it back. A silent one is still
//! attached, so nothing would: its own pictures do.
use crate::engine::{
    capture_resilience::capture_promoted_notice, launch_watch, EngineError, Session, STANDBY_LEG_ID,
};
use cerastream_ipc::events::Event;
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longer than the gap between two pictures of a slow camera: black never flashes over an
/// input that still plays.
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
    /// Go to black once the input on air has been silent for too long. `since` stands in for
    /// a program that never had a picture. An SRT input has a loss rule of its own.
    pub(in crate::engine) fn cover_silence(&mut self, since: Instant) -> Result<(), EngineError> {
        if self.srt.is_some() || self.active == STANDBY_LEG_ID {
            return Ok(());
        }
        let last = self.metrics.lock().last_buffer.unwrap_or(since);
        if last.elapsed() <= SILENT_AFTER {
            return Ok(());
        }
        let covered = self
            .leg_pad(&self.active)
            .map(|pad| Covered::watch(&self.active, pad));
        self.stand_by()?;
        self.picture.covered = covered;
        Ok(())
    }

    /// Put a covered input back once it plays again, as a returning camera ends standby.
    pub(in crate::engine) fn uncover(&mut self, now: Instant) -> Option<Event> {
        let covered = self.picture.covered.as_ref()?;
        let attached = self.leg_pad(&covered.id) == Some(&covered.pad);
        let waits = self.active == STANDBY_LEG_ID && attached;
        if waits && !covered.pictures.lock().fresh(now) {
            return None;
        }
        let id = covered.id.clone();
        self.picture.covered = None;
        if !waits {
            return None;
        }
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
