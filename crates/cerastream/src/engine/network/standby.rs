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

mod cut;

/// Longer than any gap between live frames, short enough for black within two seconds.
pub(super) const LOST_AFTER: Duration = Duration::from_millis(1500);
const STEADY_AFTER: Duration = Duration::from_millis(500);
const REBUILD_EVERY: Duration = Duration::from_secs(1);
pub(in crate::engine) const SOUND_READY: &str = "cerastream-srt-sound-ready";

/// The decoded frames of one unit.
#[derive(Default)]
pub(in crate::engine) struct VideoFlow {
    run: Mutex<Option<Run>>,
    arrived: Condvar,
    pending_sound: Mutex<Option<(gst::Seqnum, Duration)>>,
    cut: Mutex<cut::ReturnCut>,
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
        *self.pending_sound.lock() = None;
        self.cut.lock().reset_reader();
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

    fn waiting_for_sound(&self, now: Instant) -> bool {
        let Some((_, budget)) = *self.pending_sound.lock() else {
            return false;
        };
        // A track that never produces usable sound cannot hold video indefinitely.
        let Some(first) = self.run.lock().as_ref().map(|run| run.first) else {
            return false;
        };
        let elapsed = now.saturating_duration_since(first);
        elapsed < budget || (elapsed < budget * 2 && self.cut.lock().buffered(now))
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
        if input.audio {
            cut::watch_video(switch, &flow)?;
        }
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

    pub(in crate::engine) fn id(&self) -> &str {
        &self.id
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
        // Start it with decoded video, but never hold it beyond one input
        // latency window: the mux needs silence even before a reader connects.
        let latency = switch.property::<u64>("min-upstream-latency");
        cut::watch_sound(switch, &self.flow, Duration::from_nanos(latency))?;
        let silence = switch
            .sink_pads()
            .into_iter()
            .find(|pad| pad.property::<u32>("priority") == 1)
            .ok_or_else(|| EngineError::Internal("SRT audio has no silence pad".into()))?;
        let flow = self.flow();
        // Zero, unless this input takes over in a graph that already waits for it.
        let since = self.rate.current_running_time().unwrap_or_default();
        let until = since + gst::ClockTime::from_nseconds(latency);
        silence.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let pts = info.buffer().and_then(|buffer| buffer.pts());
            if flow.run.lock().is_some() || pts.is_some_and(|time| time >= until) {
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

// Uniform limited black has no chroma detail. Keep the publisher's exact
// description, including optional mono flags, but never change buffer layout
// or claim full range (which would need luma 0 rather than 16).
fn compatible_black(black: &gst::Caps, picture: &gst::Caps) -> bool {
    use gstreamer_video::{VideoColorRange, VideoColorimetry};

    // Only bridge omitted and explicit mono for an unambiguous single view.
    // Already matching modes retain their existing flag handling.
    const ZERO_FLAGS: &str =
        "video/x-raw(ANY),multiview-flags=(GstVideoMultiviewFlagsSet)0:ffffffff";
    let has_mode = |caps: &gst::Caps| {
        caps.structure(0)
            .is_some_and(|s| s.has_field("multiview-mode"))
    };
    let single_view = |caps: &gst::Caps| {
        let Some(s) = caps.structure(0) else {
            return false;
        };
        let mode = s.get_optional::<&str>("multiview-mode");
        caps.is_fixed()
            && matches!(mode, Ok(None | Some("mono")))
            && matches!(s.get_optional::<i32>("views"), Ok(None | Some(1)))
            && (!s.has_field("multiview-flags")
                || ZERO_FLAGS
                    .parse::<gst::Caps>()
                    .is_ok_and(|zero| caps.is_subset(&zero)))
    };
    let bridge_mono =
        has_mode(black) != has_mode(picture) && single_view(black) && single_view(picture);
    let layout = |mut caps: gst::Caps| {
        if let Some(s) = caps.make_mut().structure_mut(0) {
            if bridge_mono {
                s.remove_field("multiview-mode");
            }
            s.remove_fields(["colorimetry", "chroma-site", "multiview-flags"]);
        }
        caps
    };
    picture
        .structure(0)
        .and_then(|s| s.get::<&str>("colorimetry").ok())
        .and_then(|label| label.parse::<VideoColorimetry>().ok())
        .is_some_and(|color| {
            matches!(
                color.range(),
                VideoColorRange::Range16_235 | VideoColorRange::Unknown
            )
        })
        && layout(black.clone()) == layout(picture.clone())
}

impl Session {
    fn match_srt_black(&self, id: &str) {
        let Some(black) = self.leg_pad(STANDBY_LEG_ID) else {
            return;
        };
        // The queue's source still has the original synthetic caps even
        // after a previous loss. The switch replays its sink's sticky events
        // for the first selected buffer, which may already be waiting there.
        let Some(default) = black.peer().and_then(|pad| pad.current_caps()) else {
            return;
        };
        let picture = self
            .switch
            .as_ref()
            .and_then(|switch| switch.static_pad("src"))
            .filter(|src| {
                cut::stream(src)
                    .is_some_and(|seq| self.leg_pad(id).and_then(cut::stream) == Some(seq))
            })
            .and_then(|src| src.current_caps())
            .filter(|caps| compatible_black(&default, caps))
            .unwrap_or(default);
        if let Err(error) = black.store_sticky_event(&gst::event::Caps::new(&picture)) {
            cerastream_core::jlog!(Warning, "SRT standby caps not stored: {error}");
        }
    }

    /// Point the program at `id` in the same turn that decided it, as `switch_input`
    /// does, so an operator's switch is never overwritten by an older decision.
    pub(in crate::engine) fn show(&mut self, id: &str) -> Result<(), EngineError> {
        let (Some(switch), Some(pad)) = (&self.switch, self.leg_pad(id)) else {
            return Err(EngineError::DeviceNotFound(id.to_string()));
        };
        let mut next = self.switch_engine.clone();
        next.switch_to(id)
            .map_err(|error| EngineError::Internal(format!("switch: {error}")))?;
        crate::engine::launch_watch::Selection::begin(switch, pad)?.apply()?;
        self.switch_engine = next;
        self.switched(id);
        Ok(())
    }

    pub(in crate::engine) fn record_standby(&mut self) {
        self.standby_since
            .get_or_insert_with(std::time::SystemTime::now);
        self.enter_standby_bitrate_floor();
    }

    pub(in crate::engine) fn leave_standby(&mut self) {
        if let Some(srt) = &self.srt {
            srt.flow.cut.lock().cancel();
        }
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
            srt.flow.cut.lock().close();
            self.match_srt_black(&srt.id);
            if let Err(error) = self.show(STANDBY_LEG_ID) {
                srt.flow.cut.lock().cancel();
                cerastream_core::jlog!(Error, "SRT input standby refused: {error}");
                on_air = false;
            } else {
                self.record_standby();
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

    pub(in crate::engine) fn try_srt_return(&mut self, now: Instant) -> Option<Event> {
        let mut srt = self.srt.take()?;
        let notice = if srt.lost
            && !srt.rebuild
            && !srt.unit.broken()
            && srt.flow.steady(now)
            && (self.active != STANDBY_LEG_ID || !srt.flow.waiting_for_sound(now))
        {
            self.return_srt(&mut srt)
        } else {
            None
        };
        self.srt = Some(srt);
        notice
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
            srt.flow.cut.lock().arm();
            if let Err(error) = self.show(&srt.id) {
                srt.flow.cut.lock().close();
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
        if notice.is_none() {
            notice = session.try_srt_return(now);
        }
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

    const RAW: &str = "video/x-raw,format=I420,width=1280,height=720,framerate=30/1,pixel-aspect-ratio=1/1,interlace-mode=progressive";

    fn mono_black() -> gst::Caps {
        format!("{RAW},colorimetry=bt709,multiview-mode=mono")
            .parse()
            .unwrap()
    }

    #[test]
    fn standby_mono_keeps_only_the_current_publishers_exact_caps() {
        use crate::engine::srt_ingest_standby_tests::params;
        use cerastream_core::config::{AudioBackend, Config};
        use cerastream_hal::HardwareKind;

        gst::init().unwrap();
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let mut request = params("srt");
        request.resolution = Some("1280x720".into());
        let session = engine
            .build_session_with_audio_backend(&request, AudioBackend::Alsa)
            .unwrap();
        let id = session.srt.as_ref().unwrap().id();
        let input = session.leg_pad(id).unwrap();
        let output = session.switch.as_ref().unwrap().static_pad("src").unwrap();
        let black = session.leg_pad(STANDBY_LEG_ID).unwrap();
        // Supply the queue's original caps without starting its streaming task.
        black.peer().unwrap().unlink(black).unwrap();
        let source = gst::Pad::builder(gst::PadDirection::Src).build();
        source.link(black).unwrap();
        let default = mono_black();
        let jpeg = format!("{RAW},colorimetry=bt601,chroma-site=jpeg");
        let picture = jpeg.parse::<gst::Caps>().unwrap();
        let explicit = format!("{jpeg},multiview-mode=mono")
            .parse::<gst::Caps>()
            .unwrap();
        let publisher = gst::event::StreamStart::new(id);
        let standby = gst::event::StreamStart::new(STANDBY_LEG_ID);
        for (pad, start, caps) in [
            (&source, &standby, &default),
            (black, &standby, &default),
            (input, &publisher, &explicit),
            (&output, &publisher, &explicit),
        ] {
            pad.set_active(true).unwrap();
            pad.store_sticky_event(start).unwrap();
            pad.store_sticky_event(&gst::event::Caps::new(caps))
                .unwrap();
        }
        session.match_srt_black(id);
        assert_eq!(black.current_caps().unwrap(), explicit);

        // Same leg name, different stream. Reset the prior match to synthetic black.
        let next = gst::event::StreamStart::new(id);
        input.store_sticky_event(&next).unwrap();
        assert_ne!(next.seqnum(), publisher.seqnum());
        assert_eq!(cut::stream(input), Some(next.seqnum()));
        assert_eq!(cut::stream(&output), Some(publisher.seqnum()));
        assert_eq!(output.current_caps().unwrap(), explicit);
        session.match_srt_black(id);
        assert_eq!(black.current_caps().unwrap(), default);

        output.store_sticky_event(&next).unwrap();
        for pad in [input, &output] {
            pad.store_sticky_event(&gst::event::Caps::new(&picture))
                .unwrap();
            assert_eq!(cut::stream(pad), Some(next.seqnum()));
            assert_eq!(pad.current_caps().unwrap(), picture);
        }
        session.match_srt_black(id);
        let selected = black.current_caps().unwrap();
        for pad in [input, &output, black, &source] {
            pad.set_active(false).unwrap();
        }
        assert_eq!(selected, picture);
    }

    #[test]
    fn standby_mono_rejects_other_views_range_memory_and_layout() {
        gst::init().unwrap();
        let black = mono_black();
        let mono = format!("{RAW},colorimetry=bt601,multiview-mode=mono");
        let stereo = mono.replace("=mono", "=side-by-side").parse().unwrap();
        assert!(!compatible_black(&black, &stereo));
        for other in [
            format!("{mono},views=(int)2"),
            mono.replace("bt601", "1:3:0:0"),
            mono.replace("video/x-raw", "video/x-raw(memory:DMABuf)"),
            mono.replace("I420", "NV12"),
            mono.replace("1280", "640"),
        ] {
            for candidate in [other.clone(), other.replace(",multiview-mode=mono", "")] {
                assert!(
                    !compatible_black(&black, &candidate.parse().unwrap()),
                    "{candidate}"
                );
            }
        }
    }

    #[test]
    fn standby_mono_checks_flags_only_when_equating_omitted_and_explicit_mode() {
        gst::init().unwrap();
        let black = mono_black();
        let flags = |mode: &str, bits| {
            format!("{RAW},colorimetry=bt601,chroma-site=jpeg{mode},multiview-flags=(GstVideoMultiviewFlagsSet){bits}:ffffffff")
                .parse::<gst::Caps>()
                .unwrap()
        };
        let mono = ",multiview-mode=mono";
        // Already matching layouts keep the original flag handling.
        assert!(compatible_black(&black, &flags(mono, 0)));
        assert!(compatible_black(&black, &flags(mono, 1)));
        assert!(compatible_black(&flags("", 0), &flags("", 1)));

        // Only the new equivalence must rule out conflicting flags on either side.
        assert!(!compatible_black(&black, &flags("", 1)));
        assert!(!compatible_black(&flags(mono, 1), &flags("", 0)));
        assert!(!compatible_black(&flags("", 1), &flags(mono, 0)));
        assert!(!compatible_black(&flags("", 0), &flags(mono, 1)));
        assert!(compatible_black(&black, &flags("", 0)));
        assert!(compatible_black(&flags("", 0), &flags(mono, 0)));
    }

    #[test]
    fn limited_black_accepts_partial_yuv_labels_but_not_full_range_or_other_layouts() {
        gst::init().unwrap();
        let caps = |format, color| {
            format!("video/x-raw,format={format},width=1920,height=1080,framerate=60/1,colorimetry={color}")
                .parse::<gst::Caps>()
                .unwrap()
        };
        let black = caps("NV12", "bt709");
        for label in ["0:3:0:0", "2:3:0:0"] {
            assert!(compatible_black(&black, &caps("NV12", label)));
        }
        assert!(!compatible_black(&black, &caps("NV12", "1:3:0:0")));
        assert!(!compatible_black(&black, &caps("I420", "bt709")));
    }

    #[test]
    fn steady_return_waits_for_the_publisher_sound_not_silence() {
        use crate::engine::srt_ingest_standby_tests::{observe_switch, params};
        use cerastream_core::config::{AudioBackend, Config};
        use cerastream_hal::HardwareKind;

        gst::init().unwrap();
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let mut session = engine
            .build_session_with_audio_backend(&params("srt"), AudioBackend::Alsa)
            .unwrap();
        let mut srt = session.srt.take().unwrap();
        let id = srt.id.clone();
        let start = Instant::now();
        session.lose_srt(&mut srt).unwrap();
        srt.flow.reset();
        srt.flow.note(start);
        srt.flow.note(start + STEADY_AFTER);
        let audio = session.pipeline.by_name("a_in_embedded_switch").unwrap();
        let bus = session.pipeline.bus().unwrap();
        bus.set_flushing(false);
        session.srt = Some(srt);
        engine.inner.lock().session = Some(session);
        let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::from_seconds(2));
        let output = observe_switch(&audio, &clock);
        let track = |name: &str| {
            let pad = audio.static_pad(name).unwrap();
            let caps = "audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=2";
            assert!(pad.send_event(gst::event::StreamStart::new(name)));
            assert!(pad.send_event(gst::event::Caps::new(&caps.parse().unwrap())));
            let segment = gst::FormattedSegment::<gst::ClockTime>::new();
            assert!(pad.send_event(gst::event::Segment::new(&segment)));
            pad
        };
        let push = |pad: &gst::Pad, ms| {
            let mut buffer = gst::Buffer::with_size(3840).unwrap();
            let time = gst::ClockTime::from_mseconds(ms);
            buffer.get_mut().unwrap().set_pts(time);
            pad.chain(buffer).unwrap();
            assert_eq!(output.try_recv(), Ok(time));
        };
        let active = || engine.inner.lock().session.as_ref().unwrap().active.clone();
        let silence = track("sink_1");
        let sound = track("sink_0");
        push(&silence, 0);
        engine.follow_srt(start + STEADY_AFTER);
        let before = active();
        push(&sound, 1100);
        audio.set_state(gst::State::Null).unwrap();
        assert_eq!(before, STANDBY_LEG_ID, "sound is still queued");
        let notice = bus.pop_filtered(&[gst::MessageType::Element]).unwrap();
        assert!(notice.structure().unwrap().has_name(SOUND_READY));
        let router = crate::engine::capture_rebind::bus_error::CaptureErrorRouter::live(
            Arc::clone(&engine.inner),
        );
        assert!(router.route_srt_sound().is_some());
        assert_eq!(active(), id, "the matching sound released the picture");
    }

    #[test]
    fn missing_or_stalled_sound_cannot_keep_a_reader_on_black() {
        gst::init().unwrap();
        let flow = VideoFlow::default();
        let start = Instant::now();
        let budget = Duration::from_millis(825);
        flow.note(start);
        flow.note(start + STEADY_AFTER);
        assert!(!flow.waiting_for_sound(start + STEADY_AFTER));
        *flow.pending_sound.lock() = Some((gst::Seqnum::next(), budget));
        assert!(flow.waiting_for_sound(start + STEADY_AFTER));
        assert!(!flow.waiting_for_sound(start + budget));
        flow.reset();
        flow.note(start);
        assert!(!flow.waiting_for_sound(start + STEADY_AFTER));
    }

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
