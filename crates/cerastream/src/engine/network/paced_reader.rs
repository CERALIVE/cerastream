//! Holds an `srtsrc` caller back between redials.
//!
//! With `auto-reconnect` on, `gst_srt_object_read` posts a warning, closes, reopens
//! and retries inside one read, with no wait of its own. The on-device gateway
//! refuses a reader at once while nobody publishes, so the engine dialed it 64 to 88
//! times a second (CERALIVE/CeraUI#812). `GstBin` handles that warning on the
//! reader's own streaming thread, before the redial, so this bin can wait there.
//!
//! The waiting thread holds the reader's stream lock. NULL and EOS need that lock, so
//! both must release the wait before they reach the reader.

use std::time::{Duration, Instant};

use cerastream_ipc::error::EngineError;
use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};
use parking_lot::{Condvar, Mutex};

pub(super) const REDIAL_WAIT: Duration = Duration::from_secs(1);

mod imp {
    use super::*;

    #[derive(Default)]
    pub(super) struct Gate {
        pub(super) wait: Duration,
        released: bool,
        #[cfg(test)]
        pub(super) parked: bool,
    }

    #[derive(Default)]
    pub struct PacedReader {
        pub(super) gate: Mutex<Gate>,
        pub(super) changed: Condvar,
    }

    impl PacedReader {
        pub(super) fn set_released(&self, released: bool) {
            self.gate.lock().released = released;
            self.changed.notify_all();
        }

        pub(super) fn park(&self) {
            let mut gate = self.gate.lock();
            let deadline = Instant::now() + gate.wait;
            #[cfg(test)]
            {
                gate.parked = true;
                self.changed.notify_all();
            }
            self.changed
                .wait_while_until(&mut gate, |gate| !gate.released, deadline);
            #[cfg(test)]
            {
                gate.parked = false;
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PacedReader {
        const NAME: &'static str = "CerastreamPacedReader";
        type Type = super::PacedReader;
        type ParentType = gst::Bin;
    }

    impl ObjectImpl for PacedReader {}
    impl GstObjectImpl for PacedReader {}

    impl ElementImpl for PacedReader {
        fn change_state(
            &self,
            transition: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            match transition {
                gst::StateChange::ReadyToPaused | gst::StateChange::PausedToPlaying => {
                    self.set_released(false);
                }
                gst::StateChange::PlayingToPaused | gst::StateChange::PausedToReady => {
                    self.set_released(true);
                }
                _ => {}
            }
            self.parent_change_state(transition)
        }

        fn send_event(&self, event: gst::Event) -> bool {
            if event.type_() == gst::EventType::Eos {
                self.set_released(true);
            }
            self.parent_send_event(event)
        }
    }

    impl BinImpl for PacedReader {
        fn handle_message(&self, message: gst::Message) {
            let redialing = message.type_() == gst::MessageType::Warning;
            self.parent_handle_message(message);
            if redialing {
                self.park();
            }
        }
    }
}

glib::wrapper! {
    pub struct PacedReader(ObjectSubclass<imp::PacedReader>)
        @extends gst::Bin, gst::Element, gst::Object,
        @implements gst::ChildProxy;
}

impl PacedReader {
    pub(in crate::engine) fn wrap(
        source: &gst::Element,
        wait: Duration,
    ) -> Result<Self, EngineError> {
        let reader: Self = glib::Object::new();
        reader.imp().gate.lock().wait = wait;
        reader
            .add(source)
            .map_err(|error| EngineError::Internal(format!("add paced reader: {error}")))?;
        let pad = source
            .static_pad("src")
            .ok_or_else(|| EngineError::Internal("paced reader has no src pad".to_string()))?;
        let ghost = gst::GhostPad::with_target(&pad)
            .map_err(|error| EngineError::Internal(format!("expose paced reader: {error}")))?;
        reader
            .add_pad(&ghost)
            .map_err(|error| EngineError::Internal(format!("expose paced reader: {error}")))?;
        Ok(reader)
    }
}

#[cfg(test)]
impl PacedReader {
    pub(in crate::engine) fn wait_parked(&self, bound: Duration) -> bool {
        let imp = self.imp();
        let mut gate = imp.gate.lock();
        !imp.changed
            .wait_while_for(&mut gate, |gate| !gate.parked, bound)
            .timed_out()
    }

    pub(in crate::engine) fn release(&self) {
        self.imp().set_released(true);
    }
}
