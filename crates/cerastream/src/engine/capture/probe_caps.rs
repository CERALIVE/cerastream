use std::str::FromStr;

use cerastream_core::graph::GraphSpec;
use cerastream_ipc::error::EngineError;
use gstreamer as gst;

pub(super) fn for_sink(leg: &GraphSpec) -> Result<GraphSpec, EngineError> {
    let mut probe = leg.clone();
    let mut after_rga = false;
    for element in &mut probe.elements {
        after_rga |= element.factory == "rgaconvert";
        if !after_rga || element.factory != "capsfilter" {
            continue;
        }
        for (_, value) in element.props.iter_mut().filter(|(key, _)| key == "caps") {
            let mut caps = gst::Caps::from_str(value)
                .map_err(|error| EngineError::Internal(format!("capture probe caps: {error}")))?;
            // No encoder pool exists here. Select RGA's own pool without changing
            // the live graph's negotiation of mappable DMA-BUFs with MPP.
            for (structure, features) in caps.make_mut().iter_with_features_mut() {
                if structure.name() == "video/x-raw"
                    && features.contains("memory:SystemMemory")
                    && !features.is_any()
                {
                    features.remove("memory:SystemMemory");
                    features.add("memory:DMABuf");
                }
            }
            *value = caps.to_string();
        }
    }
    Ok(probe)
}
