//! The engine's interaudio hand-over topology. Opening and ownership stay in audio.

use std::str::FromStr;

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::switching::DEFAULT_AUDIO_CAPS;
use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;

use super::encode::{link, make, property_error};

pub(super) fn attach_capture(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
    channel: &str,
) -> Result<gst::Element, EngineError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    let sink = make("interaudiosink")?;
    sink.set_property_checked("channel", channel)
        .map_err(property_error)?;
    pipeline
        .add_many([source, &convert, &resample, &capsfilter, &sink])
        .map_err(|e| EngineError::Internal(format!("add PipeWire capture bridge: {e}")))?;
    link(source, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &sink)?;
    Ok(sink)
}

pub(super) fn program_source(channel: &str) -> Result<gst::Element, EngineError> {
    let source = make("interaudiosrc")?;
    source
        .set_property_checked("channel", channel)
        .map_err(property_error)?;
    Ok(source)
}
