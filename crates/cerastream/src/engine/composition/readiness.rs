use gstreamer as gst;
use gstreamer::prelude::*;

use super::{available, COMPOSITOR_FACTORY};
use crate::engine::platform_plan::PlatformPlan;

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompositionReadiness {
    pub(crate) composition: bool,
    pub(crate) geometry: bool,
}

impl From<bool> for CompositionReadiness {
    fn from(composition: bool) -> Self {
        // A composition-only trial says nothing about geometry support.
        Self {
            composition,
            geometry: false,
        }
    }
}

pub(in crate::engine) fn probe(plan: PlatformPlan) -> CompositionReadiness {
    let composition = available(plan);
    let geometry = composition && geometry_trial();
    CompositionReadiness {
        composition,
        geometry,
    }
}

fn geometry_trial() -> bool {
    let Ok(element) = gst::ElementFactory::make(COMPOSITOR_FACTORY).build() else {
        return false;
    };
    let custom = element.find_property("layout").is_some_and(|property| {
        gst::glib::EnumClass::with_type(property.value_type())
            .is_some_and(|class| class.value_by_nick("custom").is_some())
    });
    let Some(pad) = element.request_pad_simple("sink_0") else {
        return false;
    };
    let xpos = pad.find_property("xpos").is_some();
    element.release_request_pad(&pad);
    custom && xpos
}
