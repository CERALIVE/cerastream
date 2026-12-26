//! A one-picture input graph. No decoder, converter, clocked output or audio.
use super::{frame, measure::CLOSE, Size};
use crate::engine::{
    capture::{hdmi_capture_route, hdmirx, orientation::ExactMode, HdmiCaptureRoute},
    encode::{link, make, make_from_spec, property_error},
    mic_routes::CaptureRelease,
    network::{self, late_h265::LateH265},
    platform_plan::PlatformPlan,
    probe::run_video_probe,
};
use cerastream_core::graph::{apply_properties, ElementSpec, VideoCodec};
use cerastream_core::sources::{InputKind, SourceSpec};
use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;
use std::time::{Duration, Instant};

const MISSING: EngineError = EngineError::NoPictureToMatch;

enum Seen {
    Picture(Size),
    /// The publisher came just now, and its video is only there over SRT.
    LateH265,
}

pub(super) fn read(
    plan: PlatformPlan,
    input: super::measure::Input,
    owner: &CaptureRelease,
) -> Result<Size, EngineError> {
    let mut kind = network::gateway::reader_for(input.kind, Some(owner), owner.cancel())?;
    loop {
        match read_from(plan, kind, input.exact, owner)? {
            Seen::Picture(size) => return Ok(size),
            Seen::LateH265 => kind = network::gateway::OVER_SRT,
        }
    }
}

fn read_from(
    plan: PlatformPlan,
    kind: InputKind,
    exact: Option<ExactMode>,
    owner: &CaptureRelease,
) -> Result<Seen, EngineError> {
    owner.admit()?;
    let pipeline = gst::Pipeline::new();
    let caps = "video/x-raw;image/jpeg;video/x-h264,stream-format=byte-stream,alignment=au;video/x-h265,stream-format=byte-stream,alignment=au"
        .parse::<gst::Caps>().map_err(|_| MISSING)?;
    let sink = AppSink::builder()
        .caps(&caps)
        .sync(false)
        .max_buffers(1)
        .build();
    pipeline.add(&sink).map_err(|_| MISSING)?;
    match kind {
        InputKind::SrtIngest { .. } | InputKind::RtmpLocalhost => {
            network_input(&pipeline, &kind, &sink)?;
        }
        _ => {
            let specs = camera_specs(plan, kind, exact)?;
            let mut previous = None;
            for spec in specs {
                let element = make_from_spec(&spec)?;
                apply_properties(&element, &spec).map_err(property_error)?;
                pipeline.add(&element).map_err(|_| MISSING)?;
                if let Some(from) = previous {
                    link(&from, &element)?;
                }
                previous = Some(element);
            }
            link(&previous.ok_or(MISSING)?, sink.upcast_ref())?;
        }
    }
    let until = owner.deadline(Duration::from_secs(4) + CLOSE);
    let left = move || until.saturating_duration_since(Instant::now() + CLOSE);
    let cancel = owner.cancel();
    let mut late = LateH265::of(&pipeline);
    run_video_probe(&pipeline, Some(owner), move |pipeline| {
        pipeline.set_state(gst::State::Playing).ok()?;
        while !left().is_zero() && cancel.as_ref().is_none_or(|c| c.check().is_ok()) {
            let wait = left().min(Duration::from_millis(20));
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::try_from(wait).ok()?) {
                if let Some(size) = frame::aspect(sample.caps()?, sample.buffer()?) {
                    return Some(Seen::Picture(size));
                }
            } else if sink.is_eos() {
                break;
            } else if late.as_mut().is_some_and(LateH265::published) {
                return Some(Seen::LateH265);
            }
        }
        None
    })?
    .ok_or(MISSING)
}

fn camera_specs(
    plan: PlatformPlan,
    kind: InputKind,
    exact: Option<ExactMode>,
) -> Result<Vec<ElementSpec>, EngineError> {
    if let (HdmiCaptureRoute::Hdmirx, InputKind::HdmiV4l2 { device }) =
        (hdmi_capture_route(plan, &kind), &kind)
    {
        let current = hdmirx::node::probe(device).map_err(|_| MISSING)?;
        return hdmirx::source(device, &current).map_err(|_| MISSING);
    }
    let parser = match &kind {
        InputKind::UvcH264 { .. } => Some(VideoCodec::H264.info().parser_factory),
        InputKind::UvcH265 { .. } => Some(VideoCodec::H265.info().parser_factory),
        InputKind::Mjpeg { .. } => Some("jpegparse"),
        InputKind::Camlink { .. } | InputKind::HdmiV4l2 { .. } => None,
        _ => return Err(MISSING),
    };
    let mut source = SourceSpec::build_camera(kind, exact);
    source.elements.extend(parser.map(ElementSpec::new));
    Ok(source.elements)
}

fn network_input(
    pipeline: &gst::Pipeline,
    kind: &InputKind,
    sink: &AppSink,
) -> Result<(), EngineError> {
    let srt = matches!(kind, InputKind::SrtIngest { .. });
    let (source, demux) = network::reader_head(kind)?;
    pipeline.add_many([&source, &demux]).map_err(|_| MISSING)?;
    link(&source, &demux)?;
    let weak = pipeline.downgrade();
    let dest = sink.static_pad("sink").ok_or(MISSING)?;
    demux.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let parser = match caps.structure(0).map(|s| s.name().as_str()) {
            Some("video/x-h264") => Some(VideoCodec::H264.info().parser_factory),
            Some("video/x-h265") if srt => Some(VideoCodec::H265.info().parser_factory),
            _ => None,
        };
        let Some(parser) = parser.filter(|_| !dest.is_linked()) else {
            network::drain(pad);
            return;
        };
        let attach = || -> Result<(), EngineError> {
            let parser = make(parser)?;
            pipeline.add(&parser).map_err(|_| MISSING)?;
            parser
                .static_pad("src")
                .ok_or(MISSING)?
                .link(&dest)
                .map_err(|_| MISSING)?;
            parser.sync_state_with_parent().map_err(|_| MISSING)?;
            pad.link(&parser.static_pad("sink").ok_or(MISSING)?)
                .map_err(|_| MISSING)?;
            Ok(())
        };
        if let Err(error) = attach() {
            gst::element_error!(pipeline, gst::StreamError::Failed, ("{error}"));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_feed_audio_before_video_keeps_both_demuxers_reading() {
        gst::init().unwrap();
        let mut results = Vec::new();
        for (kind, factory) in [
            (InputKind::RtmpLocalhost, "flvdemux"),
            (InputKind::SrtIngest { port: 4001 }, "tsdemux"),
        ] {
            let pipeline = gst::Pipeline::new();
            let sink = AppSink::builder().build();
            pipeline.add(&sink).unwrap();
            network_input(&pipeline, &kind, &sink).unwrap();
            let demux = pipeline
                .children()
                .into_iter()
                .find(|e| e.factory().is_some_and(|f| f.name() == factory))
                .unwrap();
            // Deliver the first AAC payload before a video pad exists, as
            // happens when the publisher is waiting for its next keyframe.
            let audio = gst::Pad::builder(gst::PadDirection::Src)
                .name("audio")
                .build();
            audio.set_active(true).unwrap();
            audio.push_event(gst::event::StreamStart::new("audio"));
            audio.push_event(gst::event::Caps::new(
                &gst::Caps::builder("audio/mpeg")
                    .field("mpegversion", 4)
                    .build(),
            ));
            demux.add_pad(&audio).unwrap();
            audio.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
                gst::ClockTime,
            >::new()));
            results.push((
                factory,
                audio.push(gst::Buffer::from_slice([0x21_u8, 0x10])),
            ));
            assert!(!sink.static_pad("sink").unwrap().is_linked());
        }
        assert_eq!(
            results,
            [
                ("flvdemux", Ok(gst::FlowSuccess::Ok)),
                ("tsdemux", Ok(gst::FlowSuccess::Ok))
            ]
        );
    }
}
