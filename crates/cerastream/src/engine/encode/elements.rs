//! Element construction and error mapping shared by engine graph builders.

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;

pub(crate) fn make(factory: &str) -> Result<gst::Element, EngineError> {
    if gst::ElementFactory::find(factory).is_none() {
        return Err(EngineError::Internal(format!(
            "required GStreamer element '{factory}' is not installed"
        )));
    }
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| EngineError::Internal(format!("build '{factory}': {e}")))
}

pub(crate) fn link(from: &gst::Element, to: &gst::Element) -> Result<(), EngineError> {
    from.link(to)
        .map_err(|e| EngineError::Internal(format!("link {} -> {}: {e}", from.name(), to.name())))
}

pub(crate) fn property_error(error: cerastream_core::graph::GraphError) -> EngineError {
    EngineError::Internal(error.to_string())
}
