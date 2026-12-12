//! Only retirement can end the program. A live capture leg may end without it.

use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

// The drain runs on its own native worker, after the session has been detached.
// Track the exact graph, not an operator-wide flag or a seqnum a demuxer can replace.
static DRAINING: Mutex<Vec<gst::Pipeline>> = Mutex::new(Vec::new());

pub(super) struct Drain<'a>(&'a gst::Pipeline);

impl<'a> Drain<'a> {
    pub(super) fn begin(pipeline: &'a gst::Pipeline) -> Self {
        DRAINING.lock().push(pipeline.clone());
        Self(pipeline)
    }
}

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        let mut draining = DRAINING.lock();
        if let Some(index) = draining.iter().position(|pipeline| pipeline == self.0) {
            draining.swap_remove(index);
        }
    }
}

pub(super) fn contain(pad: &gst::Pad, on_end: impl Fn(&gst::Pad) + Send + Sync + 'static) {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        if !info
            .event()
            .is_some_and(|event| event.type_() == gst::EventType::Eos)
        {
            return gst::PadProbeReturn::Ok;
        }
        let mut parent = pad.parent();
        while let Some(object) = parent {
            parent = object.parent();
            if let Ok(pipeline) = object.downcast::<gst::Pipeline>() {
                if DRAINING.lock().contains(&pipeline) {
                    return gst::PadProbeReturn::Ok;
                }
                on_end(pad);
                break;
            }
        }
        gst::PadProbeReturn::Drop
    });
}

pub(super) fn contain_camera(pad: &gst::Pad) {
    contain(pad, |pad| {
        // Use the normal bus path even for EOS with no preceding source error.
        // The streaming task must not try to select or tear down its own leg.
        if let Some(tail) = pad.parent_element() {
            gst::element_error!(tail, gst::ResourceError::Read, ("Live capture ended"));
        }
    });
}
