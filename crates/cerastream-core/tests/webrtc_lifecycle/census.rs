use gst::{glib, prelude::*, subclass::prelude::*};
use gstreamer as gst;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Census(pub parking_lot::Mutex<Vec<glib::WeakRef<gst::Element>>>);

    #[glib::object_subclass]
    impl ObjectSubclass for Census {
        const NAME: &'static str = "CerastreamWebrtcLifecycleCensus";
        type Type = super::Census;
        type ParentType = gst::Tracer;
    }

    impl ObjectImpl for Census {
        fn constructed(&self) {
            self.parent_constructed();
            self.register_hook(TracerHook::BinAddPost);
        }
    }

    impl GstObjectImpl for Census {}
    impl TracerImpl for Census {
        fn bin_add_post(&self, _ts: u64, bin: &gst::Bin, element: &gst::Element, success: bool) {
            if success
                && bin.is::<gst::Pipeline>()
                && bin.name() == "webrtc_preview"
                && element.name() == "webrtc_bin"
            {
                self.0.lock().push(element.downgrade());
            }
        }
    }
}

glib::wrapper! {
    pub struct Census(ObjectSubclass<imp::Census>) @extends gst::Tracer, gst::Object;
}

impl Census {
    pub fn take(&self) -> Vec<glib::WeakRef<gst::Element>> {
        std::mem::take(&mut *self.imp().0.lock())
    }
}
