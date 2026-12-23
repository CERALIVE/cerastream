//! Lets `rtmp2src` dial again while the on-device gateway has nothing to serve yet.
//!
//! The gateway closes a reader that arrives before a publisher's first pictures.
//! `rtmp2src` then ends its stream, and a Start fails at once. Until the first media this
//! bin keeps that end to itself and starts the source again. Whoever started the reader
//! ends the attempts: `stop_redials` in `network` calls off the next one as soon as the
//! graph is given up, before it is taken down.
//!
//! A gateway that refuses the connection itself is a fault, and is still reported.
//!
//! Never `rtmpsrc` here. To end a read, it closes its librtmp session on the thread that
//! asks, while its own thread still uses it. If the gateway closes at that moment too, both
//! free the same tables and the engine crashes. If the gateway says nothing, the read does
//! not end, and a Stop waits for it. `rtmp2src` ends its reads under a lock. It does lose a
//! connection that is not answered yet, so this bin hangs up first: see `rtmp_line`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cerastream_ipc::error::EngineError;
use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};
use gstreamer_base::{prelude::*, BaseSrc};
use parking_lot::Mutex;

use super::rtmp_line::Line;

/// Short, because the first keyframe has to arrive within the same Start as well.
pub(super) const REDIAL_WAIT: Duration = Duration::from_millis(250);

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct RtmpReader {
        pub(super) served: AtomicBool,
        told: AtomicBool,
        pub(super) retired: Mutex<bool>,
        pub(super) line: OnceLock<Arc<Line>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RtmpReader {
        const NAME: &'static str = "CerastreamRtmpReader";
        type Type = super::RtmpReader;
        type ParentType = gst::Bin;
    }

    impl ObjectImpl for RtmpReader {}
    impl GstObjectImpl for RtmpReader {}

    impl ElementImpl for RtmpReader {
        fn change_state(
            &self,
            transition: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            // `redial` must not start the source again once this bin has closed it.
            if transition == gst::StateChange::PausedToReady {
                self.obj().retire();
                // The source reports the hang-up, but it does not dial again for it.
                self.told.store(true, Ordering::Release);
                if let Some(line) = self.line.get() {
                    line.hang_up();
                }
            }
            self.parent_change_state(transition)
        }
    }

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
        // `flvdemux` then keeps the publisher's timestamps. From a source that counts in
        // bytes, it would start its own clock at the first one.
        source
            .downcast_ref::<BaseSrc>()
            .ok_or_else(|| EngineError::Internal("RTMP reader is not a source".to_string()))?
            .set_format(gst::Format::Time);
        let reader: Self = glib::Object::new();
        let line = Arc::clone(reader.imp().line.get_or_init(|| Line::of(source)));
        reader
            .add(source)
            .map_err(|error| EngineError::Internal(format!("add RTMP reader: {error}")))?;
        let pad = source
            .static_pad("src")
            .ok_or_else(|| EngineError::Internal("RTMP reader has no src pad".to_string()))?;
        let owner = reader.downgrade();
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |pad, info| {
                let Some(event) = info.event() else {
                    if let Some(reader) = owner.upgrade() {
                        reader.imp().served.store(true, Ordering::Release);
                    }
                    // `rtmp2src` ends the connection of a stream it plays by itself.
                    line.free();
                    return gst::PadProbeReturn::Remove;
                };
                if event.type_() != gst::EventType::Eos {
                    return gst::PadProbeReturn::Ok;
                }
                redial(pad, owner.clone(), Arc::clone(&line));
                gst::PadProbeReturn::Drop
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

/// Only a source that starts anew connects again. Nothing here waits for the gateway, so
/// `retire` can wait for it.
fn redial(pad: &gst::Pad, reader: glib::WeakRef<RtmpReader>, line: Arc<Line>) {
    if let Some(source) = pad.parent_element() {
        source.call_async(move |source| {
            std::thread::sleep(REDIAL_WAIT);
            let Some(reader) = reader.upgrade() else {
                return;
            };
            let retired = reader.imp().retired.lock();
            if *retired {
                return;
            }
            // An end of stream sent from outside can come while the source still connects.
            line.hang_up();
            let stopped = source.set_state(gst::State::Ready);
            line.free();
            if stopped.is_err() || source.sync_state_with_parent().is_err() {
                cerastream_core::jlog!(Warning, "RTMP input could not dial again");
            }
        });
    }
}
