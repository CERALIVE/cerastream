use super::*;
use gst::subclass::prelude::*;

pub(in crate::engine) const INPUT_LOST: &str = "cerastream-input-lost";

glib::wrapper! {
    pub struct Program(ObjectSubclass<imp::Program>)
        @extends gst::Pipeline, gst::Bin, gst::Element, gst::Object;
}

pub(in crate::engine) fn pipeline() -> gst::Pipeline {
    glib::Object::new::<Program>().upcast()
}

pub(in crate::engine) fn watch(pipeline: &gst::Pipeline) -> Option<Arc<Watch>> {
    Some(Arc::clone(&pipeline.downcast_ref::<Program>()?.imp().graph))
}

impl Watch {
    pub(in crate::engine) fn failure(&self, open: Open) -> String {
        self.state
            .lock()
            .inputs
            .get(&open)
            .and_then(|i| i.failed.clone())
            .unwrap_or_default()
    }
    pub(in crate::engine) fn source(&self, src: Option<&gst::Object>) -> Option<Open> {
        let mut current = src.cloned();
        while let Some(object) = current {
            {
                let bindings = self.bindings.lock();
                if let Some(binding) = bindings.iter().find(|b| {
                    b.children
                        .iter()
                        .any(|e| e.upgrade().as_ref() == Some(&object))
                }) {
                    return Some(binding.open);
                }
            }
            current = object.parent();
        }
        None
    }

    pub(in crate::engine) fn ingest_ended(&self, pad: &gst::Pad) {
        if let Some(open) = self.token(pad) {
            let mut state = self.state.lock();
            if state.selected == Some(open) {
                state.ended = true;
            }
        }
    }

    pub(in crate::engine) fn loss(&self, open: Open, reason: String) -> bool {
        let mut state = self.state.lock();
        if state.retired {
            return false;
        }
        let Some(input) = state.inputs.get_mut(&open) else {
            return false;
        };
        if input.failed.is_some() {
            return false;
        }
        input.failed = Some(reason);
        if input.joining {
            return false;
        }
        let early = input.eos_before_send;
        state.note_camera_loss(Some(open), "input", early);
        true
    }
}

mod imp {
    use super::*;
    use crate::engine::capture_rebind::bus_error;
    #[derive(Default)]
    pub struct Program {
        pub(super) graph: Arc<Watch>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Program {
        const NAME: &'static str = "CerastreamProgram";
        type Type = super::Program;
        type ParentType = gst::Pipeline;
    }
    impl ObjectImpl for Program {}
    impl GstObjectImpl for Program {}
    impl PipelineImpl for Program {}

    impl ElementImpl for Program {
        fn post_message(&self, msg: gst::Message) -> bool {
            if matches!(
                msg.view(),
                gst::MessageView::Eos(_) | gst::MessageView::Error(_)
            ) {
                self.graph.state.lock().ended = true;
            }
            self.parent_post_message(msg)
        }
    }

    impl BinImpl for Program {
        fn handle_message(&self, msg: gst::Message) {
            match msg.view() {
                gst::MessageView::Error(err) => {
                    // A test picture off air fails the switch that waits for it, not the
                    // program and not a camera.
                    if msg.src().is_some_and(|src| {
                        self.graph
                            .patterns
                            .lock()
                            .iter()
                            .filter_map(std::sync::Weak::upgrade)
                            .any(|p| p.contains(src) && p.intercept_error())
                    }) {
                        return;
                    }
                    if let Some(open) = self.graph.source(msg.src()) {
                        // Default GstBin error handling fails the pending state change
                        // before the application bus sees it. Queue only a wakeup;
                        // the durable loss remains on this exact attachment.
                        if self.graph.loss(open, err.error().to_string()) {
                            let note = gst::message::Application::builder(
                                gst::Structure::new_empty(INPUT_LOST),
                            )
                            .src(&*self.obj())
                            .build();
                            self.parent_post_message(note);
                        }
                        return;
                    }
                    let camera = bus_error::attribute_bus_error(msg.src());
                    let mut state = self.graph.state.lock();
                    if !state.provisional && bus_error::layout_outlives(msg.src()) {
                        // Straight to the router. GstBin would post it again as the
                        // end of the program.
                        drop(state);
                        self.parent_post_message(msg);
                        return;
                    }
                    if !state.ended {
                        state.failed_camera = camera;
                    }
                    state.ended = true;
                }
                gst::MessageView::Element(e)
                    if e.structure()
                        .is_some_and(|s| s.has_name(crate::engine::network::INGEST_ENDED)) =>
                {
                    if let Some(pad) = msg.src().and_then(|s| s.downcast_ref::<gst::Pad>()) {
                        self.graph.ingest_ended(pad);
                    }
                }
                _ => {}
            }
            self.parent_handle_message(msg);
        }
    }
}
