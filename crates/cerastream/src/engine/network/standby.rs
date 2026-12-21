//! Covers a lost SRT input with black, and brings it back by itself.
//!
//! The reader retries inside one read and says nothing while its publisher is away, so
//! the only honest sign of a live input is a decoded frame.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::Event;
use gstreamer::{self as gst, prelude::*};
use parking_lot::{Condvar, Mutex};

use super::super::authority::CutIn;
use super::super::capture_resilience::capture_promoted_notice;
use super::super::composition::op;
use super::super::encode::property_error;
use super::super::{Engine, Session, STANDBY_LEG_ID};
use super::srt_unit::{SrtInput, SrtUnit, AUDIO, VIDEO};

/// Longer than any gap between live frames, short enough for black within two seconds.
pub(super) const LOST_AFTER: Duration = Duration::from_millis(1500);
const STEADY_AFTER: Duration = Duration::from_millis(500);
const REBUILD_EVERY: Duration = Duration::from_secs(1);

/// The decoded frames of one unit.
#[derive(Default)]
pub(in crate::engine) struct VideoFlow {
    run: Mutex<Option<Run>>,
    arrived: Condvar,
}

struct Run {
    first: Instant,
    last: Instant,
    /// The frames once stopped for as long as a loss takes. This stays when they come back
    /// before anyone looked, because the decoder ran across that gap.
    gap: bool,
}

impl VideoFlow {
    fn note(&self, now: Instant) {
        let mut run = self.run.lock();
        if let Some(run) = run.as_mut() {
            run.gap |= now.saturating_duration_since(run.last) >= LOST_AFTER;
            run.last = now;
        } else {
            *run = Some(Run {
                first: now,
                last: now,
                gap: false,
            });
        }
        self.arrived.notify_all();
    }

    fn reset(&self) {
        *self.run.lock() = None;
    }

    fn lost(&self, now: Instant) -> bool {
        self.run
            .lock()
            .as_ref()
            .is_none_or(|run| run.gap || now.saturating_duration_since(run.last) >= LOST_AFTER)
    }

    /// Whether there was video and it ended, unlike an input that never had any.
    fn stopped(&self, now: Instant) -> bool {
        self.run.lock().is_some() && self.lost(now)
    }

    fn steady(&self, now: Instant) -> bool {
        !self.lost(now)
            && self
                .run
                .lock()
                .as_ref()
                .is_some_and(|run| run.last.duration_since(run.first) >= STEADY_AFTER)
    }

    /// `check` ends the wait early; it is asked again at least every 20 ms.
    pub(in crate::engine) fn wait_first(
        &self,
        deadline: Instant,
        check: impl Fn() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let mut run = self.run.lock();
        while run.is_none() {
            check()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(EngineError::Internal(
                    "pipeline did not reach PLAYING: no video arrived on the SRT input".into(),
                ));
            }
            let slice = deadline.min(now + Duration::from_millis(20));
            self.arrived.wait_until(&mut run, slice);
        }
        Ok(())
    }
}

/// The session's SRT input: the unit that reads it now and where its tracks go.
pub(in crate::engine) struct SrtLeg {
    id: String,
    input: SrtInput,
    unit: SrtUnit,
    flow: Arc<VideoFlow>,
    video: gst::Pad,
    rate: gst::Element,
    audio: Option<gst::Pad>,
    lost: bool,
    rebuild: bool,
    rebuilt_at: Option<Instant>,
}

impl SrtLeg {
    pub(super) fn splice(
        pipeline: &gst::Pipeline,
        switch: &gst::Element,
        id: String,
        input: SrtInput,
        video: gst::Pad,
        rate: gst::Element,
    ) -> Result<Self, EngineError> {
        let flow = Arc::new(VideoFlow::default());
        let frames = Arc::clone(&flow);
        video.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            frames.note(Instant::now());
            gst::PadProbeReturn::Ok
        });
        let unit = SrtUnit::build(&input)?;
        unit.announce_latency(switch)?;
        add_unit(pipeline, &unit, &video, None)?;
        Ok(Self {
            id,
            input,
            unit,
            flow,
            video,
            rate,
            audio: None,
            lost: false,
            rebuild: false,
            rebuilt_at: None,
        })
    }

    pub(in crate::engine) fn takes_audio(&self) -> bool {
        self.input.audio
    }

    pub(in crate::engine) fn connect_audio(
        &mut self,
        switch: &gst::Element,
        sink: gst::Pad,
    ) -> Result<(), EngineError> {
        self.unit.announce_latency(switch)?;
        // Silence at time zero would arm a timeout ahead of the first sound.
        // Start it with decoded video, even if the publisher has no sound.
        let silence = switch
            .sink_pads()
            .into_iter()
            .find(|pad| pad.property::<u32>("priority") == 1)
            .ok_or_else(|| EngineError::Internal("SRT audio has no silence pad".into()))?;
        let flow = self.flow();
        silence.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if flow.run.lock().is_some() {
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Drop
            }
        });
        switch
            .set_property_checked("immediate-fallback", true)
            .map_err(property_error)?;
        link_output(&self.unit, AUDIO, &sink)?;
        self.audio = Some(sink);
        Ok(())
    }

    pub(in crate::engine) fn flow(&self) -> Arc<VideoFlow> {
        Arc::clone(&self.flow)
    }

    #[cfg(test)]
    pub(in crate::engine) fn unit(&self) -> SrtUnit {
        self.unit.clone()
    }

    #[cfg(test)]
    pub(in crate::engine) fn refuse_next_start(&self) {
        self.input
            .refuse_start
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(in crate::engine) fn is_rebuilding(&self) -> bool {
        self.rebuild
    }

    #[cfg(test)]
    pub(in crate::engine) fn replace_rate(&mut self, rate: gst::Element) -> gst::Element {
        std::mem::replace(&mut self.rate, rate)
    }

    #[cfg(test)]
    pub(in crate::engine) fn is_lost(&self) -> bool {
        self.lost
    }

    /// Point this input, and every unit built after it, at a test's own gateway.
    #[cfg(test)]
    pub(in crate::engine) fn retarget(&mut self, port: u16) {
        self.input.port = port;
        let reader = self
            .unit
            .iterate_recurse()
            .into_iter()
            .map(Result::unwrap)
            .find(|element| element.factory().is_some_and(|f| f.name() == "srtsrc"))
            .unwrap();
        reader.set_property("uri", cerastream_core::sources::srt_ingest_uri(port));
    }

    pub(in crate::engine) fn has_no_video(&self, now: Instant) -> bool {
        self.lost || self.unit.broken() || self.flow.lost(now)
    }
}

struct SrtJob {
    /// Build a new unit, or only close what this one no longer uses.
    rebuild: bool,
    session_id: String,
    pipeline: gst::Pipeline,
    old: SrtUnit,
    input: SrtInput,
    flow: Arc<VideoFlow>,
    video: gst::Pad,
    rate: gst::Element,
    audio: Option<gst::Pad>,
}

impl Session {
    /// Point the program at `id` in the same turn that decided it, as `switch_input`
    /// does, so an operator's switch is never overwritten by an older decision.
    fn show(&mut self, id: &str) -> Result<(), EngineError> {
        let (Some(switch), Some(pad)) = (&self.switch, self.leg_pad(id)) else {
            return Err(EngineError::DeviceNotFound(id.to_string()));
        };
        let mut next = self.switch_engine.clone();
        next.switch_to(id)
            .map_err(|error| EngineError::Internal(format!("switch: {error}")))?;
        switch
            .set_property_checked("active-pad", pad)
            .map_err(property_error)?;
        self.switch_engine = next;
        self.active = id.to_string();
        Ok(())
    }

    pub(in crate::engine) fn leave_standby(&mut self) {
        self.standby_since = None;
        self.exit_standby_bitrate_floor();
    }

    fn lose_srt(&mut self, srt: &mut SrtLeg) -> Option<Event> {
        srt.lost = true;
        cerastream_core::jlog!(
            Warning,
            "SRT input lost: {}",
            if srt.unit.broken() {
                "its stream ended or changed"
            } else {
                "no video"
            }
        );
        let mut on_air = self.active == srt.id;
        if on_air {
            if let Err(error) = self.show(STANDBY_LEG_ID) {
                cerastream_core::jlog!(Error, "SRT input standby refused: {error}");
                on_air = false;
            } else {
                self.standby_since = Some(std::time::SystemTime::now());
                self.enter_standby_bitrate_floor();
            }
        }
        let _ = self.switch_engine.source_lost(&srt.id);
        on_air.then(|| Event::Error {
            seq: 0,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some("SRT input lost; streaming standby until its publisher returns".into()),
            selected: false,
            capture_cause: None,
        })
    }

    fn return_srt(&mut self, srt: &mut SrtLeg) -> Option<Event> {
        let mut next = self.switch_engine.clone();
        if let Err(error) = next
            .source_reattached(&srt.id)
            .and_then(|_| next.pre_rolled(&srt.id))
        {
            cerastream_core::jlog!(Error, "SRT input return refused: {error}");
            return None;
        }
        let lost = std::mem::replace(&mut self.switch_engine, next);
        let on_air = self.active == STANDBY_LEG_ID;
        if on_air {
            if let Err(error) = self.show(&srt.id) {
                cerastream_core::jlog!(Error, "SRT input return refused, trying again: {error}");
                self.switch_engine = lost;
                return None;
            }
            self.leave_standby();
        }
        srt.lost = false;
        cerastream_core::jlog!(Info, "SRT input has steady video again");
        on_air.then(|| capture_promoted_notice(&srt.id))
    }
}

impl Engine {
    /// Run-loop tick: black while the SRT input has no video, its own picture once that
    /// is steady again, and a fresh unit for every loss.
    pub fn network_ingest_tick(&self) {
        let (notice, job) = self.follow_srt(Instant::now());
        if let Some(notice) = notice {
            self.publish(notice);
        }
        if let Some(job) = job {
            self.run_srt_job(job);
        }
    }

    fn follow_srt(&self, now: Instant) -> (Option<Event>, Option<SrtJob>) {
        let mut inner = self.inner.lock();
        if inner.change_in_flight || inner.operator_stop_matched() {
            return (None, None);
        }
        let Some(session) = inner.session.as_mut() else {
            return (None, None);
        };
        let Some(mut srt) = session.srt.take() else {
            return (None, None);
        };
        let mut notice = None;
        if !srt.lost && srt.has_no_video(now) {
            notice = session.lose_srt(&mut srt);
        }
        // A decoder never runs across a gap, so every end of the video needs a new unit.
        if srt.unit.broken() || (srt.lost && srt.flow.stopped(now)) {
            srt.rebuild = true;
        } else if srt.lost && !srt.rebuild && srt.flow.steady(now) {
            notice = session.return_srt(&mut srt);
        }
        let due = srt.rebuild
            && srt
                .rebuilt_at
                .is_none_or(|at| now.saturating_duration_since(at) >= REBUILD_EVERY);
        if due {
            srt.rebuilt_at = Some(now);
        }
        let job = (due || srt.unit.has_retired()).then(|| SrtJob {
            rebuild: due,
            session_id: session.session_id.clone(),
            pipeline: session.pipeline.clone(),
            old: srt.unit.clone(),
            input: srt.input.clone(),
            flow: Arc::clone(&srt.flow),
            video: srt.video.clone(),
            rate: srt.rate.clone(),
            audio: srt.audio.clone(),
        });
        session.srt = Some(srt);
        (notice, job)
    }

    fn run_srt_job(&self, job: SrtJob) {
        // Teardown waits for this job, and a matched Stop refuses its next step.
        let (_release_owner, custody) = {
            let inner = self.inner.lock();
            let Some(session) = inner
                .session
                .as_ref()
                .filter(|session| session.session_id == job.session_id)
            else {
                return;
            };
            let Ok(custody) =
                self.admit_native(&inner, &job.pipeline, &session.native, CutIn::Camera, None)
            else {
                return;
            };
            (self.kept_capture.hold_job(), custody)
        };
        {
            let Ok(_close) = custody.next::<op::Prepare>("srt-close") else {
                return;
            };
            if !job.rebuild {
                job.old
                    .close_retired(|element| self.kept_capture.close(element));
                return;
            }
            for name in [VIDEO, AUDIO] {
                let output = job.old.output(name);
                if let Some((output, sink)) = output.and_then(|pad| pad.peer().map(|to| (pad, to)))
                {
                    let _ = output.unlink(&sink);
                }
            }
            // The next unit waits for a confirmed close; the next tick asks again.
            if !self.kept_capture.close(&job.old) {
                cerastream_core::jlog!(Warning, "SRT input still closing, rebuilding it later");
                return;
            }
            let _ = job.pipeline.remove(&job.old);
        }
        let Ok(_attach) = custody.next::<op::Attach>("srt-attach") else {
            return;
        };
        job.flow.reset();
        if let Some(codec) = &job.input.codec {
            codec.forget();
        }
        let unit = match SrtUnit::build(&job.input).and_then(|unit| {
            reset_video_rate(&job.rate)?;
            add_unit(&job.pipeline, &unit, &job.video, job.audio.as_ref())?;
            Ok(unit)
        }) {
            Ok(unit) => unit,
            Err(error) => {
                cerastream_core::jlog!(Error, "SRT input not rebuilt, trying again: {error}");
                return;
            }
        };
        #[cfg(test)]
        let refused = job
            .input
            .refuse_start
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        #[cfg(not(test))]
        let refused = false;
        let started = !refused && unit.sync_state_with_parent().is_ok();
        let mut inner = self.inner.lock();
        let srt = inner
            .session
            .as_mut()
            .filter(|session| session.session_id == job.session_id)
            .and_then(|session| session.srt.as_mut());
        if let Some(srt) = srt {
            // Kept even if it did not start, so the next tick closes it like any other.
            srt.unit = unit;
            srt.rebuild = !started;
            if started {
                cerastream_core::jlog!(Info, "SRT input rebuilt, waiting for its publisher");
            } else {
                cerastream_core::jlog!(Error, "SRT input did not start, trying again");
            }
            return;
        }
        drop(inner);
        self.kept_capture.close(&unit);
        let _ = job.pipeline.remove(&unit);
    }
}

// Across a long gap videorate can push the new picture under the held
// picture's caps. Clear both while the reader is disconnected.
fn reset_video_rate(rate: &gst::Element) -> Result<(), EngineError> {
    rate.set_state(gst::State::Ready)
        .map_err(|error| EngineError::Internal(format!("reset SRT video rate: {error}")))?;
    rate.sync_state_with_parent()
        .map_err(|error| EngineError::Internal(format!("resume SRT video rate: {error}")))
}

/// Added and linked before it starts, so nothing it sends can find an open end.
fn add_unit(
    pipeline: &gst::Pipeline,
    unit: &SrtUnit,
    video: &gst::Pad,
    audio: Option<&gst::Pad>,
) -> Result<(), EngineError> {
    pipeline
        .add(unit)
        .map_err(|error| EngineError::Internal(format!("add SRT input: {error}")))?;
    let linked = link_output(unit, VIDEO, video)
        .and_then(|()| audio.map_or(Ok(()), |audio| link_output(unit, AUDIO, audio)));
    if linked.is_err() {
        let _ = pipeline.remove(unit);
    }
    linked
}

fn link_output(unit: &SrtUnit, name: &str, sink: &gst::Pad) -> Result<(), EngineError> {
    unit.output(name)
        .ok_or_else(|| EngineError::Internal(format!("SRT input has no {name} output")))?
        .link(sink)
        .map(|_| ())
        .map_err(|error| EngineError::Internal(format!("link SRT {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rate_reset_or_resume_refuses_the_return() {
        gst::init().unwrap();
        for failure in ["paused-to-ready", "ready-to-paused"] {
            let pipeline = gst::Pipeline::new();
            let sink = gst::ElementFactory::make("fakesink")
                .property("async", false)
                .build()
                .unwrap();
            pipeline.add(&sink).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            sink.set_property_from_str_checked("state-error", failure)
                .unwrap();
            let result = reset_video_rate(&sink);
            sink.set_property_from_str_checked("state-error", "none")
                .unwrap();
            pipeline.set_state(gst::State::Null).unwrap();
            assert!(matches!(result, Err(EngineError::Internal(_))), "{failure}");
        }
    }

    #[test]
    fn rate_reset_keeps_the_adapter_open_and_matches_its_parent() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        pipeline.set_state(gst::State::Paused).unwrap();
        sink.set_property_from_str_checked("state-error", "ready-to-null")
            .unwrap();
        let result = reset_video_rate(&sink);
        let state = sink.current_state();
        sink.set_property_from_str_checked("state-error", "none")
            .unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        result.unwrap();
        assert_eq!(state, gst::State::Paused);
    }

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn an_input_is_lost_after_its_limit_and_steady_only_after_a_fresh_run() {
        let (flow, start) = (VideoFlow::default(), Instant::now());
        assert!(flow.lost(start), "no frame yet");
        assert!(!flow.stopped(start), "and none that ended");
        for ms in [0, 200, 400] {
            flow.note(at(start, ms));
        }
        assert!(!flow.steady(at(start, 400)), "400 ms is not a run yet");
        flow.note(at(start, 600));
        assert!(flow.steady(at(start, 600)), "5 frames a second is enough");
        assert!(!flow.lost(at(start, 2099)));
        assert!(flow.lost(at(start, 2100)));
        assert!(flow.stopped(at(start, 2100)));
        assert!(!flow.steady(at(start, 2100)));

        flow.reset();
        assert!(flow.lost(at(start, 2100)), "a new unit starts with nothing");
        flow.note(at(start, 5000));
        assert!(!flow.lost(at(start, 5000)));
        assert!(!flow.steady(at(start, 5000)), "it needs a run of its own");
        flow.note(at(start, 5500));
        assert!(flow.steady(at(start, 5500)));
    }

    #[test]
    fn a_gap_that_ended_before_anyone_looked_is_still_a_loss() {
        let (flow, start) = (VideoFlow::default(), Instant::now());
        flow.note(start);
        assert!(!flow.lost(at(start, 1400)), "the last look before the gap");
        for ms in [1550, 1600, 2600] {
            flow.note(at(start, ms));
            let now = at(start, ms);
            assert!(
                flow.lost(now) && flow.stopped(now) && !flow.steady(now),
                "{ms}"
            );
        }
        flow.reset();
        flow.note(at(start, 3000));
        assert!(
            !flow.lost(at(start, 3000)),
            "only the next unit is free of it"
        );
    }
}
