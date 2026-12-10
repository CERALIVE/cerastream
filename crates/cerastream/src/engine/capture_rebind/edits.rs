//! Native camera edits prepared under `inner` and executed after releasing it.

use super::*;
use crate::engine::audio_mix::Opening;

#[derive(Default)]
pub(in crate::engine) struct CameraEdits(Vec<Edit>);

enum Edit {
    Discard {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        elements: Vec<gst::Element>,
    },
    Remove {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        leg: Leg,
        unlink: bool,
        target: Option<CaptureLegTarget>,
    },
    Select {
        _admitted: Opening,
        switch: gst::Element,
        pad: gst::Pad,
    },
}

impl CameraEdits {
    pub(in crate::engine) fn run(self, kept: Option<&CaptureRelease>) {
        for edit in self.0 {
            match edit {
                Edit::Discard {
                    _admitted,
                    pipeline,
                    elements,
                } => {
                    for element in elements.iter().rev() {
                        if let Some(kept) = kept {
                            kept.close(element);
                            let _ = pipeline.remove(element);
                        } else if element.set_state(gst::State::Null).is_ok() {
                            let _ = pipeline.remove(element);
                        }
                    }
                }
                Edit::Remove {
                    _admitted,
                    pipeline,
                    leg,
                    unlink,
                    target,
                } => {
                    if unlink {
                        if let Some(peer) = leg.sink_pad.peer() {
                            let _ = peer.unlink(&leg.sink_pad);
                        }
                        if let Some(target) = target {
                            target.release_pad(&leg.sink_pad);
                        }
                    }
                    // Do not remove an element whose close has not been proved
                    // unless the retained capture owner has taken custody of it.
                    for element in leg.elements.iter().rev() {
                        if let Some(kept) = kept {
                            kept.close(element);
                        } else if element.set_state(gst::State::Null).is_err() {
                            cerastream_core::jlog!(Error, "lost camera refused NULL: {}", leg.id);
                            break;
                        } else {
                            continue;
                        }
                    }
                    for element in &leg.elements {
                        let (_, state, _) = element.state(gst::ClockTime::ZERO);
                        if state == gst::State::Null || kept.is_some() {
                            let _ = pipeline.remove(element);
                        }
                    }
                }
                Edit::Select {
                    _admitted,
                    switch,
                    pad,
                } => {
                    if let Err(error) = switch.set_property_checked("active-pad", &pad) {
                        cerastream_core::jlog!(Error, "capture automatic switch refused: {error}");
                    }
                }
            }
        }
    }

    pub(super) fn discard(
        &mut self,
        admitted: Opening,
        pipeline: gst::Pipeline,
        elements: Vec<gst::Element>,
    ) {
        self.0.push(Edit::Discard {
            _admitted: admitted,
            pipeline,
            elements,
        });
    }

    pub(super) fn remove(&mut self, session: &mut Session, id: &str, unlink: bool) {
        let Some(pos) = session.legs.iter().position(|leg| leg.id == id) else {
            return;
        };
        let Some(admitted) = session.native.steps().open() else {
            return;
        };
        self.0.push(Edit::Remove {
            _admitted: admitted,
            pipeline: session.pipeline.clone(),
            leg: session.legs.remove(pos),
            unlink,
            target: session.capture_targets.get(id).cloned(),
        });
        let _ = session.switch_engine.source_lost(id);
        if let Some(ctx) = session.rebind.as_mut() {
            ctx.record_self_release(id);
            ctx.committed_at.remove(id);
        }
    }

    pub(super) fn select(
        &mut self,
        session: &Session,
        switch: &gst::Element,
        pad: gst::Pad,
    ) -> bool {
        let Some(admitted) = session.native.steps().open() else {
            return false;
        };
        self.0.push(Edit::Select {
            _admitted: admitted,
            switch: switch.clone(),
            pad,
        });
        true
    }
}
