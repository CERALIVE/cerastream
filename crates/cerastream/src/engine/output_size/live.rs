//! Observe the next actual buffer without adding a second source or changing
//! negotiation. Only the selected branch is walked, starting from its own pad.
use super::{frame, Size};
use crate::engine::{Session, SessionMode};
use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};
use std::time::Duration;

pub(in crate::engine) enum Live {
    Camera(Vec<gst::Element>),
    Branch(gst::Pad),
    Passthrough(gst::Pipeline),
}

impl Session {
    pub(in crate::engine) fn live_picture(&self, id: &str) -> Option<Live> {
        if self.mode == SessionMode::Passthrough && self.active == id {
            return Some(Live::Passthrough(self.pipeline.clone()));
        }
        let leg = self.legs.iter().find(|leg| leg.id == id)?;
        if leg.is_capture {
            Some(Live::Camera(leg.elements.clone()))
        } else {
            Some(Live::Branch(leg.sink_pad.clone()))
        }
    }
}

fn converter(element: &gst::Element) -> bool {
    element.factory().is_some_and(|f| {
        matches!(
            f.name().as_str(),
            "videoconvert" | "videoscale" | "rgaconvert" | "videoconvertscale"
        )
    })
}

impl Live {
    fn pad(self) -> Option<gst::Pad> {
        match self {
            Self::Camera(elements) => elements
                .iter()
                .find(|e| converter(e))
                .and_then(|e| e.static_pad("sink"))
                // An exact HDMI input bypasses the converter.
                .or_else(|| elements.first()?.static_pad("src")),
            Self::Passthrough(pipeline) => pipeline
                .children()
                .iter()
                .find(|e| {
                    e.factory()
                        .is_some_and(|f| matches!(f.name().as_str(), "h264parse" | "h265parse"))
                })?
                .static_pad("src"),
            Self::Branch(mut pad) => {
                let mut first = None;
                while let Some(element) = pad.peer().and_then(|peer| peer.parent_element()) {
                    if converter(&element) {
                        pad = element.static_pad("sink")?;
                        first = Some(pad.clone());
                    } else if first.is_some() {
                        break;
                    } else {
                        pad = element.static_pad("sink")?;
                    }
                }
                first
            }
        }
    }

    pub(in crate::engine) async fn next(
        self,
        current: impl Fn() -> Result<(), EngineError>,
    ) -> Result<Size, EngineError> {
        let pad = self.pad().ok_or(EngineError::NoPictureToMatch)?;
        let (sent, received) = tokio::sync::oneshot::channel();
        let sent = parking_lot::Mutex::new(Some(sent));
        let probe = pad
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let (Some(buffer), Some(caps)) = (info.buffer(), pad.current_caps()) {
                    if let Some(size) = frame::aspect(&caps, buffer) {
                        let sender = sent.lock().take();
                        if let Some(sender) = sender {
                            let _reader = sender.send(size);
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            })
            .ok_or(EngineError::NoPictureToMatch)?;
        let end = tokio::time::timeout(Duration::from_secs(4), received);
        tokio::pin!(end);
        let mut check = tokio::time::interval(super::measure::SLICE);
        let result = loop {
            tokio::select! {
                picture = &mut end => break picture.ok().and_then(Result::ok).ok_or(EngineError::NoPictureToMatch),
                _ = check.tick() => if let Err(error) = current() {break Err(error)},
            }
        };
        pad.remove_probe(probe);
        result
    }
}
