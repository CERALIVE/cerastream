//! H.265 that is published over RTMP while a Start already waits for it.
//!
//! The RTMP reader is turned away then as if nobody published (see `gateway`). Every time
//! that happens, the gateway is asked over SRT too, beside the reader, which goes on
//! dialing. Once it has H.265, an SRT input takes the place of the reader. Nothing came
//! from that reader yet, so the rest of the graph, its microphones and its connection to
//! the relay stay as they are.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cerastream_ipc::error::EngineError;
use cerastream_transport::ReconnectCancel;
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;

use super::super::audio_mix::feed_srt_audio;
use super::super::build::finish_standby_start;
use super::super::lifecycle::Launch;
use super::super::mic_routes::CaptureRelease;
use super::super::{Engine, Session};
use super::gateway::{h265_over_srt, KEYFRAME_WAIT};
use super::rtmp_reader::{reader_of, RtmpReader};
use super::srt_unit::SrtInput;
use super::standby::SrtLeg;
use super::NetworkAudioBranch;

/// Callers give a Start ten seconds, so it has to answer before that.
const ANSWER_WITHIN: Duration = Duration::from_secs(9);
const CLOSE_WAIT: Duration = Duration::from_millis(500);

/// What the SRT input needs to take the place of an RTMP reader.
pub(super) struct Instead {
    pub(super) id: String,
    pub(super) input: SrtInput,
    pub(super) demux: gst::Element,
    pub(super) switch: gst::Element,
    pub(super) mux: gst::Element,
    pub(super) video: gst::Pad,
    pub(super) rate: gst::Element,
    pub(super) audio: Option<NetworkAudioBranch>,
    pub(super) audio_delay_ms: Arc<Mutex<i32>>,
}

/// Asks the gateway for H.265 while the RTMP reader of a graph waits for a publisher.
pub(in crate::engine) struct LateH265 {
    reader: RtmpReader,
    refused: usize,
    question: Option<mpsc::Receiver<bool>>,
    found: bool,
    over: Arc<ReconnectCancel>,
}

impl LateH265 {
    pub(in crate::engine) fn of(pipeline: &gst::Pipeline) -> Option<Self> {
        Some(Self {
            reader: reader_of(pipeline)?,
            refused: 0,
            question: None,
            found: false,
            over: Arc::default(),
        })
    }

    /// Whether it is there. Asks if there is a reason to, and never waits for the answer.
    pub(in crate::engine) fn published(&mut self) -> bool {
        if let Some(question) = &mut self.question {
            match question.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                answer => self.found = answer == Ok(true),
            }
            self.question = None;
            if self.found {
                cerastream_core::jlog!(Info, "RTMP input is H.265, reading it over SRT");
            }
        }
        let refused = self.reader.refused();
        if !self.found && refused != self.refused {
            self.refused = refused;
            let (answer, question) = mpsc::channel();
            let over = Arc::clone(&self.over);
            std::thread::spawn(move || {
                let _ = answer.send(h265_over_srt(over).unwrap_or(false));
            });
            self.question = Some(question);
        }
        self.found
    }
}

impl Drop for LateH265 {
    /// Ends an open question and waits until its reader is closed.
    fn drop(&mut self) {
        self.over.cancel();
        if let Some(question) = self.question.take() {
            let _closed = question.recv_timeout(CLOSE_WAIT);
        }
    }
}

impl Engine {
    /// Waits for the first picture, wherever its publisher turns up. Returns when it is due.
    pub(in crate::engine) async fn wait_for_publisher(
        &self,
        session: &mut Session,
        launch: Launch,
        mut due: Instant,
        requested: Instant,
        cancel: &impl Fn() -> bool,
    ) -> Result<Instant, EngineError> {
        let Some(late) = LateH265::of(&session.pipeline) else {
            self.wait_for_program(session, launch, due, cancel).await?;
            return Ok(due);
        };
        let late = Mutex::new(late);
        let leave = || cancel() || late.lock().published();
        let waited = self.wait_for_program(session, launch, due, &leave).await;
        let late = late.into_inner();
        let found = late.found;
        let _ended = tokio::task::spawn_blocking(move || drop(late)).await;
        if !found || cancel() {
            return waited.map(|()| due);
        }
        if session.read_over_srt(&self.kept_capture).await? {
            // It starts with a keyframe, which can take longer than what is left.
            let keyframe = Instant::now() + KEYFRAME_WAIT;
            due = due.max(keyframe.min(requested + ANSWER_WITHIN));
        }
        self.wait_for_program(session, launch, due, cancel).await?;
        Ok(due)
    }
}

impl Session {
    /// `false` if the RTMP reader was served after all.
    async fn read_over_srt(&mut self, kept: &Arc<CaptureRelease>) -> Result<bool, EngineError> {
        let (pipeline, kept) = (self.pipeline.clone(), Arc::clone(kept));
        let taken = tokio::task::spawn_blocking(move || take_place(&pipeline, &kept));
        let taken = taken
            .await
            .map_err(|error| EngineError::Internal(format!("read RTMP input over SRT: {error}")))?;
        let Some(srt) = taken? else {
            return Ok(false);
        };
        self.srt = Some(srt);
        finish_standby_start(self);
        Ok(true)
    }
}

fn take_place(
    pipeline: &gst::Pipeline,
    kept: &CaptureRelease,
) -> Result<Option<SrtLeg>, EngineError> {
    let failed = |what: &str| EngineError::Internal(format!("read RTMP input over SRT: {what}"));
    let Some(reader) = reader_of(pipeline) else {
        return Ok(None);
    };
    // Nothing comes from it after this, not even from a dial that is under way.
    reader.retire();
    let Some(instead) = reader.take_instead().filter(|_| !reader.served()) else {
        return Ok(None);
    };
    for element in [reader.upcast_ref(), &instead.demux] {
        if !kept.close(element) {
            return Err(failed("the RTMP reader does not close"));
        }
        pipeline
            .remove(element)
            .map_err(|error| failed(&error.to_string()))?;
    }
    let before = pipeline.children();
    let mut srt = SrtLeg::splice(
        pipeline,
        &instead.switch,
        instead.id,
        instead.input,
        instead.video,
        instead.rate,
    )?;
    if let Some(branch) = &instead.audio {
        let delay_ms = instead.audio_delay_ms.lock();
        feed_srt_audio(pipeline, &instead.mux, branch, *delay_ms, &mut srt)?;
    }
    let mut added = pipeline.children();
    added.retain(|element| !before.contains(element));
    // A source must not start before what it feeds. The graph itself is still on its way to
    // PLAYING, so its present state is no guide.
    added.sort_by_key(|element| element.num_sink_pads() == 0);
    for element in added {
        element
            .set_state(gst::State::Playing)
            .map_err(|error| failed(&format!("start {}: {error}", element.name())))?;
    }
    pipeline
        .recalculate_latency()
        .map_err(|error| failed(&error.to_string()))?;
    Ok(Some(srt))
}
