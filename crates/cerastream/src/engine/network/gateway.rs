//! Reads an `rtmp` input over SRT when the gateway keeps its H.265 back.
//!
//! The gateway sends H.265 over RTMP only to a reader that lists `hvc1` in its `connect`.
//! `rtmp2src` has no way to do so (GStreamer 1.26.2 to 1.28.10, and main), and the
//! `flvdemux` of 1.26 cannot read it either. Over SRT the gateway serves the same program
//! whole. So it is asked before a graph is built. H.264 always stays with the RTMP reader.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::graph::VideoCodec;
use cerastream_core::sources::{InputKind, SRT_INGEST_DEFAULT_PORT};
use cerastream_ipc::error::EngineError;
use cerastream_transport::ReconnectCancel;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;

use super::super::encode::{link, make, property_error};
use super::super::mic_routes::CaptureRelease;
use super::super::probe::{network_input_codec_token, observe_then_close};
use super::{drain, rtmp_line::Line, rtmp_source, srt_source};

/// The gateway runs on this machine and lists its tracks before it sends any media.
const LIST_WAIT: Duration = Duration::from_secs(1);
/// Over SRT, a program without sound starts with its next keyframe.
pub(super) const KEYFRAME_WAIT: Duration = Duration::from_secs(3);
const SLICE: Duration = Duration::from_millis(20);
pub(in crate::engine) const OVER_SRT: InputKind = InputKind::SrtIngest {
    port: SRT_INGEST_DEFAULT_PORT,
};

/// What a graph for `asked` has to read. If the gateway does not answer, that is `asked`,
/// and the graph reports what is wrong.
pub(in crate::engine) fn reader_for(
    asked: InputKind,
    owner: Option<&CaptureRelease>,
    cancel: Option<Arc<ReconnectCancel>>,
) -> Result<InputKind, EngineError> {
    let gateway = Gateway { owner, cancel };
    if asked != InputKind::RtmpLocalhost
        || !gateway.keeps_video_from_rtmp()?
        || !gateway.has_h265_over_srt()?
    {
        return Ok(asked);
    }
    cerastream_core::jlog!(Info, "RTMP input is H.265, reading it over SRT");
    Ok(OVER_SRT)
}

/// Whether it has H.265 for a graph that is waiting already. `over` ends the question.
pub(super) fn h265_over_srt(over: Arc<ReconnectCancel>) -> Result<bool, EngineError> {
    let gateway = Gateway {
        owner: None,
        cancel: Some(over),
    };
    gateway.has_h265_over_srt()
}

struct Gateway<'a> {
    owner: Option<&'a CaptureRelease>,
    cancel: Option<Arc<ReconnectCancel>>,
}

impl Gateway<'_> {
    /// Whether it lists no video for an RTMP reader, or closes it at once. It does that for
    /// H.265 without sound, and also while nobody publishes.
    fn keeps_video_from_rtmp(&self) -> Result<bool, EngineError> {
        let source = rtmp_source()?;
        let line = Line::of(&source);
        let sink = AppSink::builder().sync(false).max_buffers(1).build();
        let pipeline = graph(&source, sink.upcast_ref())?;
        let bus = pipeline.bus();
        let answer = move |wait| {
            let wait = gst::ClockTime::try_from(wait).ok()?;
            if let Some(first) = sink.try_pull_sample(wait) {
                let list = first.buffer()?.map_readable().ok()?;
                return Some(lists_no_video(&list));
            }
            // A connection that is refused ends the stream too, but as an error.
            sink.is_eos().then(|| !failed(bus.as_ref()))
        };
        // Stopped before it is answered, the source would leave its connection behind.
        self.ask(&pipeline, LIST_WAIT, answer, move || line.hang_up())
    }

    fn has_h265_over_srt(&self) -> Result<bool, EngineError> {
        let source = srt_source(SRT_INGEST_DEFAULT_PORT)?;
        source
            .set_property_checked("auto-reconnect", false)
            .map_err(property_error)?;
        let demux = make("tsdemux")?;
        let pipeline = graph(&source, &demux)?;
        let (found, tracks) = mpsc::channel();
        let listed = found.clone();
        demux.connect_pad_added(move |_, pad| {
            drain(pad);
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            if network_input_codec_token(&caps).as_deref()
                == Some(VideoCodec::H265.info().wire_token)
            {
                let _ = found.send(true);
            }
        });
        demux.connect_no_more_pads(move |_| {
            let _ = listed.send(false);
        });
        let bus = pipeline.bus();
        let answer = move |wait| {
            let track = tracks.recv_timeout(wait).ok();
            track.or_else(|| failed(bus.as_ref()).then_some(false))
        };
        self.ask(&pipeline, KEYFRAME_WAIT, answer, || {})
    }

    /// `false` as well if there is no answer within `limit`.
    fn ask(
        &self,
        pipeline: &gst::Pipeline,
        limit: Duration,
        answer: impl Fn(Duration) -> Option<bool> + Send + 'static,
        done: impl FnOnce() + Send + 'static,
    ) -> Result<bool, EngineError> {
        let local = Instant::now() + limit;
        let until = self
            .owner
            .and_then(CaptureRelease::build_deadline)
            .map_or(local, |end| end.min(local));
        let cancel = self.cancel.clone();
        let stopped = move || cancel.as_ref().is_some_and(|token| token.check().is_err());
        let given_up = stopped.clone();
        // An unconfirmed close stays with its owner. It holds nothing the graph needs.
        let (answered, _closed) = observe_then_close(pipeline, self.owner, move |pipeline| {
            let mut answered = None;
            if pipeline.set_state(gst::State::Playing).is_ok() {
                while answered.is_none() && Instant::now() < until && !given_up() {
                    answered = answer(SLICE);
                }
            }
            done();
            answered == Some(true)
        })?;
        if stopped() {
            return Err(EngineError::StartCancelled);
        }
        Ok(answered)
    }
}

fn graph(source: &gst::Element, sink: &gst::Element) -> Result<gst::Pipeline, EngineError> {
    let pipeline = gst::Pipeline::new();
    pipeline
        .add_many([source, sink])
        .map_err(|error| EngineError::Internal(format!("add gateway reader: {error}")))?;
    link(source, sink)?;
    Ok(pipeline)
}

fn failed(bus: Option<&gst::Bus>) -> bool {
    bus.is_some_and(|bus| bus.pop_filtered(&[gst::MessageType::Error]).is_some())
}

/// Whether `onMetaData` names codec 0 for the video: the program has none for this reader.
pub(super) fn lists_no_video(message: &[u8]) -> bool {
    // The name of an AMF0 property, then type 0 for a number, then its 8 bytes.
    const VIDEO: &[u8] = b"videocodecid\0";
    let value = message
        .windows(VIDEO.len())
        .position(|part| part == VIDEO)
        .and_then(|at| message[at + VIDEO.len()..].first_chunk::<8>());
    value.is_some_and(|codec| f64::from_be_bytes(*codec) == 0.0)
}
