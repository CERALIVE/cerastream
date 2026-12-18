//! Timestamp-preserving audio hand-over. Opening and ownership stay in audio.

use std::str::FromStr;

use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::switching::DEFAULT_AUDIO_CAPS;
use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::encode::{link, make, property_error};

pub(super) fn attach_capture(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
    input: &gst::Element,
) -> Result<gst::Element, EngineError> {
    let input = input
        .clone()
        .dynamic_cast::<gst_app::AppSrc>()
        .map_err(|_| EngineError::Internal("audio bridge input is not appsrc".into()))?;
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
    // A synthetic source can bring the same private clock as its program.
    #[cfg(test)]
    if let Some(clock) = source.clock() {
        pipeline.use_clock(Some(&clock));
    }
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(
        input
            .base_time()
            .ok_or_else(|| EngineError::Internal("audio receiver has no base time".into()))?,
    );
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .max_buffers(2)
        .drop(true)
        .build();
    let weak_input = input.downgrade();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(input) = weak_input.upgrade() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let buffer = sample.buffer_owned().ok_or(gst::FlowError::Error)?;
                match input.push_buffer(buffer) {
                    Ok(_) | Err(gst::FlowError::Flushing) => Ok(gst::FlowSuccess::Ok),
                    Err(error) => Err(error),
                }
            })
            .build(),
    );
    pipeline
        .add_many([source, &convert, &resample, &capsfilter, sink.upcast_ref()])
        .map_err(|e| EngineError::Internal(format!("add PipeWire capture bridge: {e}")))?;
    link(source, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, sink.upcast_ref())?;
    Ok(sink.upcast())
}

/// Fix a program's clock and base time, once, while it is built: every capture's samples
/// are stamped on them, and a later change would move a running program's time.
pub(super) fn fix_clock(pipeline: &gst::Pipeline) {
    let clock = gst::SystemClock::obtain();
    pipeline.use_clock(Some(&clock));
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(clock.time());
}

/// The program end of a bridge, for a `program` (or a bin in it) whose clock is fixed.
pub(super) fn program_source(
    program: &impl IsA<gst::Element>,
    name: &str,
) -> Result<gst::Element, EngineError> {
    if program.start_time().is_some() {
        return Err(EngineError::Internal(
            "audio program clock is not fixed".into(),
        ));
    }
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    let source = gst_app::AppSrc::builder()
        .name(name)
        .is_live(true)
        .format(gst::Format::Time)
        .caps(&caps)
        .block(false)
        .max_bytes(0)
        .max_time(gst::ClockTime::from_mseconds(100))
        .leaky_type(gst_app::AppLeakyType::Downstream)
        .build();
    source.set_base_time(
        program
            .base_time()
            .ok_or_else(|| EngineError::Internal("audio program has no base time".into()))?,
    );
    let weak_source = source.downgrade();
    source
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio appsrc has no src pad".into()))?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let age = weak_source.upgrade().and_then(|source| {
                let now = source.current_running_time()?;
                let pts = info.buffer()?.pts()?;
                Some(now.saturating_sub(pts))
            });
            // Bound sample age even after a delayed start or downstream backpressure.
            if age.is_none_or(|age| age > gst::ClockTime::from_mseconds(20)) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
    Ok(source.upcast())
}
