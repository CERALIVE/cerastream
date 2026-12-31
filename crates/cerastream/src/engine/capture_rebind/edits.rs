//! Native camera edits prepared under `inner` and executed after releasing it.

use super::*;
use crate::engine::audio_mix::Opening;
use crate::engine::composition::admit_edit_step;
use crate::engine::Inner;
use cerastream_core::graph::properties::CheckedPropertyExt;

type Gate<'a> = (&'a parking_lot::Mutex<Inner>, CutIn);

fn admit_step(
    gate: Option<Gate<'_>>,
    pipeline: &gst::Pipeline,
) -> Result<Option<Opening>, EngineError> {
    gate.map(|(inner, path)| admit_edit_step(&inner.lock(), pipeline, path))
        .transpose()
}

#[derive(Default)]
pub(in crate::engine) struct CameraEdits(Vec<Edit>);

enum Edit {
    Report(gst::Pipeline),
    Release {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        removals: Removals,
    },
    Discard {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        elements: Vec<gst::Element>,
    },
    Remove {
        _admitted: Opening,
        _closing: removal::ClosingCamera,
        pipeline: gst::Pipeline,
        identity: Option<String>,
        leg: Leg,
        unlink: bool,
        target: Option<CaptureLegTarget>,
    },
    Select {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        selection: crate::engine::launch_watch::Selection,
    },
    Show {
        _admitted: Opening,
        pipeline: gst::Pipeline,
        pad: gst::Pad,
    },
}

impl CameraEdits {
    /// One report for the whole decision, including any automatic switch.
    pub(super) fn report(&mut self, session: &Session) {
        if !self.0.iter().any(|edit| matches!(edit, Edit::Report(_))) {
            self.0.push(Edit::Report(session.pipeline.clone()));
        }
    }

    pub(in crate::engine) fn run(self, kept: Option<&CaptureRelease>, gate: Option<Gate<'_>>) {
        let mut edits = self.0;
        // Report after selection, but never wait on a failed camera's close.
        edits.sort_by_key(|edit| match edit {
            Edit::Select { .. } | Edit::Show { .. } => 0,
            Edit::Report(_) => 1,
            Edit::Release { .. } | Edit::Remove { .. } | Edit::Discard { .. } => 2,
        });
        for edit in edits {
            match edit {
                Edit::Report(pipeline) => {
                    if let Some((inner, CutIn::Camera)) = gate {
                        inner.lock().report_camera_change(&pipeline);
                    }
                }
                Edit::Release {
                    _admitted,
                    pipeline,
                    removals,
                } => {
                    removals.service(&pipeline, kept, || admit_step(gate, &pipeline).ok());
                }
                Edit::Discard {
                    _admitted,
                    pipeline,
                    elements,
                } => {
                    for element in elements.iter().rev() {
                        let Ok(_close) = admit_step(gate, &pipeline) else {
                            // The exact parent still holds every unadmitted child.
                            break;
                        };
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
                    _closing,
                    pipeline,
                    identity,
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
                    let mut admitted = 0;
                    for element in leg.elements.iter().rev() {
                        let Ok(_close) = admit_step(gate, &pipeline) else {
                            break;
                        };
                        admitted += 1;
                        if let Some(kept) = kept {
                            if !kept.close(element) {
                                kept.identify(element, &identity);
                            }
                        } else if element.set_state(gst::State::Null).is_err() {
                            cerastream_core::jlog!(Error, "lost camera refused NULL: {}", leg.id);
                            break;
                        } else {
                            continue;
                        }
                    }
                    for element in leg.elements.iter().rev().take(admitted).rev() {
                        let (_, state, _) = element.state(gst::ClockTime::ZERO);
                        if state == gst::State::Null || kept.is_some() {
                            let _ = pipeline.remove(element);
                        }
                    }
                }
                Edit::Show {
                    _admitted,
                    pipeline,
                    pad,
                } => {
                    let Ok(_show) = admit_step(gate, &pipeline) else {
                        continue;
                    };
                    if let Err(error) = pad.set_property_checked("alpha", 1.0) {
                        cerastream_core::jlog!(Error, "layout: main camera stays hidden: {error}");
                    }
                }
                Edit::Select {
                    _admitted,
                    pipeline,
                    selection,
                } => {
                    let Ok(_select) = admit_step(gate, &pipeline) else {
                        continue;
                    };
                    if let Err(error) = selection.apply() {
                        cerastream_core::jlog!(Error, "capture automatic switch refused: {error}");
                    } else if let Some((inner, _)) = gate {
                        let mut inner = inner.lock();
                        if inner.covering_layout()
                            && !inner.operator_stop_matched()
                            && inner.session.as_ref().is_some_and(|s| {
                                s.pipeline == pipeline && !s.picture.graph.state.lock().provisional
                            })
                        {
                            inner.report_suspension();
                        }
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
        if !self.take(session, id, unlink) {
            return;
        }
        let _ = session.switch_engine.source_lost(id);
        if let Some(ctx) = session.rebind.as_mut() {
            ctx.record_self_release(id, &session.cameras);
            ctx.committed_at.remove(id);
        }
    }

    /// Take the leg of `id` out of the graph, and nothing more: one refused before the
    /// program played was never on air, so it is no live loss and no release of ours.
    /// Whether there was one to take.
    pub(in crate::engine) fn take(
        &mut self,
        session: &mut Session,
        id: &str,
        unlink: bool,
    ) -> bool {
        let Some(pos) = session.legs.iter().position(|leg| leg.id == id) else {
            return false;
        };
        let Some(admitted) = session.native.steps().open() else {
            return false;
        };
        session.picture.graph.forget(&session.legs[pos].sink_pad);
        if unlink && session.switch.is_some() && session.picture.graph.armed() {
            let removals = session.picture.removals.clone();
            removals.keep(session.legs.remove(pos), session.cameras.identity(id));
            if !session.picture.graph.state.lock().provisional {
                self.0.push(Edit::Release {
                    _admitted: admitted,
                    pipeline: session.pipeline.clone(),
                    removals,
                });
            }
            return true;
        }
        self.0.push(Edit::Remove {
            _admitted: admitted,
            _closing: session.picture.removals.closing(id),
            pipeline: session.pipeline.clone(),
            identity: session.cameras.identity(id),
            leg: session.legs.remove(pos),
            unlink,
            target: session.capture_targets.get(id).cloned(),
        });
        true
    }

    /// Draw the hidden main camera of a layout, whose place in the compositor is `pad`.
    pub(super) fn show(&mut self, session: &Session, pad: gst::Pad) -> bool {
        let Some(admitted) = session.native.steps().open() else {
            return false;
        };
        self.report(session);
        self.0.push(Edit::Show {
            _admitted: admitted,
            pipeline: session.pipeline.clone(),
            pad,
        });
        true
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
        let Ok(selection) = crate::engine::launch_watch::Selection::begin(switch, &pad) else {
            return false;
        };
        self.0.push(Edit::Select {
            _admitted: admitted,
            pipeline: session.pipeline.clone(),
            selection,
        });
        true
    }
}

impl Inner {
    fn report_camera_change(&self, pipeline: &gst::Pipeline) {
        if self.state != cerastream_ipc::messages::StreamState::Streaming
            || self.operator_stop_matched()
        {
            return;
        }
        let Some(session) = self.session.as_ref().filter(|s| s.pipeline == *pipeline) else {
            return;
        };
        let Some(bus) = self.bus.get() else { return };
        let Some(status) = self.program_status() else {
            return;
        };
        // As for an Apply verdict, sample before locking the graph against EOS.
        let state = session.picture.graph.state.lock();
        if !state.provisional && !state.ended && !state.retired {
            bus.publish(status);
        }
    }
}
