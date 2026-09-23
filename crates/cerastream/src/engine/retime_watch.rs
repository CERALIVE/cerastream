use cerastream_ipc::events::RetimeCounters;
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;

use super::Session;

const VIDEORATE_FACTORY: &str = "videorate";
const INPUT_PROPERTY: &str = "in";
const OUTPUT_PROPERTY: &str = "out";
const DROPPED_PROPERTY: &str = "drop";
const DUPLICATED_PROPERTY: &str = "duplicate";

fn read_counter(element: &gst::Element, name: &str) -> Option<u64> {
    let spec = element.find_property(name)?;
    if spec.value_type() != u64::static_type() || !spec.flags().contains(glib::ParamFlags::READABLE)
    {
        return None;
    }
    Some(element.property::<u64>(name))
}

pub(crate) fn read_retime_counters(element: &gst::Element) -> Option<RetimeCounters> {
    Some(RetimeCounters {
        input: read_counter(element, INPUT_PROPERTY)?,
        output: read_counter(element, OUTPUT_PROPERTY)?,
        dropped: read_counter(element, DROPPED_PROPERTY)?,
        duplicated: read_counter(element, DUPLICATED_PROPERTY)?,
    })
}

impl Session {
    pub(crate) fn observe_retime(&mut self) {
        let retime = self
            .legs
            .iter()
            .find(|leg| leg.id == self.active && leg.is_capture)
            .and_then(|leg| {
                leg.elements.iter().find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.name() == VIDEORATE_FACTORY)
                })
            })
            .and_then(read_retime_counters);
        self.duplicated_advanced = retime.as_ref().is_some_and(|now| {
            self.retime
                .as_ref()
                .is_some_and(|previous| now.duplicated > previous.duplicated)
        });
        self.retime = retime;
    }
}
