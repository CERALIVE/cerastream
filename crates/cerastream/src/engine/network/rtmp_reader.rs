//! Lets `rtmpsrc` dial again while the on-device gateway has nothing to serve yet.
//!
//! The gateway closes a reader that arrives before a publisher's first pictures.
//! `rtmpsrc` then reports a read error and an end of stream, and a Start fails at once.
//! Until the first media this bin keeps both to itself, and `rtmpsrc` connects again in
//! its next read. Whoever started the reader ends the attempts: `stop_redials` in `network`
//! calls off the next one as soon as the graph is given up, before it is taken down.
//!
//! A gateway that refuses the connection itself is a fault, and is still reported.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cerastream_ipc::error::EngineError;
use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};
use parking_lot::Mutex;

/// Short, because the first keyframe has to arrive within the same Start as well.
pub(super) const REDIAL_WAIT: Duration = Duration::from_millis(250);

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct RtmpReader {
        pub(super) served: AtomicBool,
        told: AtomicBool,
        pub(super) retired: Mutex<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RtmpReader {
        const NAME: &'static str = "CerastreamRtmpReader";
        type Type = super::RtmpReader;
        type ParentType = gst::Bin;
    }

    impl ObjectImpl for RtmpReader {}
    impl GstObjectImpl for RtmpReader {}
    impl ElementImpl for RtmpReader {}

    impl BinImpl for RtmpReader {
        fn handle_message(&self, message: gst::Message) {
            if let gst::MessageView::Error(error) = message.view() {
                let refused = error.error().matches(gst::ResourceError::OpenRead);
                if !refused && !self.served.load(Ordering::Acquire) {
                    if !self.told.swap(true, Ordering::AcqRel) {
                        cerastream_core::jlog!(Info, "RTMP input has no media yet, dialing again");
                    }
                    return;
                }
            }
            self.parent_handle_message(message);
        }
    }
}

glib::wrapper! {
    pub struct RtmpReader(ObjectSubclass<imp::RtmpReader>)
        @extends gst::Bin, gst::Element, gst::Object,
        @implements gst::ChildProxy;
}

impl RtmpReader {
    pub(super) fn wrap(source: &gst::Element) -> Result<Self, EngineError> {
        let reader: Self = glib::Object::new();
        reader
            .add(source)
            .map_err(|error| EngineError::Internal(format!("add RTMP reader: {error}")))?;
        let pad = source
            .static_pad("src")
            .ok_or_else(|| EngineError::Internal("RTMP reader has no src pad".to_string()))?;
        let owner = reader.downgrade();
        pad.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH,
            move |pad, info| {
                let Some(event) = info.event() else {
                    if let Some(reader) = owner.upgrade() {
                        reader.imp().served.store(true, Ordering::Release);
                    }
                    return gst::PadProbeReturn::Remove;
                };
                match event.type_() {
                    gst::EventType::Eos => {
                        redial(pad, owner.clone());
                        gst::PadProbeReturn::Drop
                    }
                    // Only `redial` sends these, and nothing left this pad yet.
                    gst::EventType::FlushStart | gst::EventType::FlushStop => {
                        gst::PadProbeReturn::Drop
                    }
                    _ => gst::PadProbeReturn::Ok,
                }
            },
        );
        let ghost = gst::GhostPad::with_target(&pad)
            .map_err(|error| EngineError::Internal(format!("expose RTMP reader: {error}")))?;
        reader
            .add_pad(&ghost)
            .map_err(|error| EngineError::Internal(format!("expose RTMP reader: {error}")))?;
        Ok(reader)
    }

    /// No attempt starts after this returns. One that is under way goes on.
    pub(super) fn retire(&self) {
        *self.imp().retired.lock() = true;
    }
}

/// A flush makes a source that ended read again. The source has nothing under way then, so
/// the flush is short and `retire` can wait for it.
fn redial(pad: &gst::Pad, reader: glib::WeakRef<RtmpReader>) {
    if let Some(source) = pad.parent_element() {
        source.call_async(move |source| {
            std::thread::sleep(REDIAL_WAIT);
            let Some(reader) = reader.upgrade() else {
                return;
            };
            let retired = reader.imp().retired.lock();
            if !*retired {
                source.send_event(gst::event::FlushStart::new());
                source.send_event(gst::event::FlushStop::new(true));
            }
        });
    }
}
