//! A retired camera stays in its parent until no push or serialized query
//! owns the sink. A busy retry must never hold a native admission.
use super::*;
use gst::glib;
use parking_lot::Mutex;
use std::sync::Arc;

fn try_stream<T>(pad: &gst::Pad, work: impl FnOnce() -> T) -> Option<T> {
    struct Unlock(*mut glib::ffi::GRecMutex);
    impl Drop for Unlock {
        fn drop(&mut self) {
            // SAFETY: The only constructor below owns one recursive acquisition
            // on this thread. The guard never leaves this synchronous scope.
            unsafe { glib::ffi::g_rec_mutex_unlock(self.0) };
        }
    }
    // SAFETY: `pad` pins a live GstPad for this call. This is the public
    // GST_PAD_STREAM_TRYLOCK field; form a raw address, not an exclusive
    // Rust reference to storage shared with GStreamer streaming threads.
    let lock = unsafe { &raw mut (*pad.as_ptr()).stream_rec_lock };
    // SAFETY: GstPad initializes this mutex before publication, clears it
    // at finalization, and GLib permits concurrent try-locks.
    if unsafe { glib::ffi::g_rec_mutex_trylock(lock) } == glib::ffi::GFALSE {
        return None;
    }
    let _guard = Unlock(lock);
    Some(work())
}

struct Removal {
    leg: Leg,
    working: Mutex<()>,
    idle: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    flushing: std::sync::Once,
}

#[derive(Clone, Default)]
pub(in crate::engine) struct Removals(Arc<Mutex<Vec<Arc<Removal>>>>);

impl Removals {
    pub(super) fn keep(&self, leg: Leg) {
        self.0.lock().push(Arc::new(Removal {
            leg,
            working: Mutex::new(()),
            idle: Mutex::default(),
            flushing: std::sync::Once::new(),
        }));
    }

    pub(in crate::engine) fn holds(&self, id: &str) -> bool {
        self.0.lock().iter().any(|r| r.leg.id == id)
    }

    pub(super) fn service<T>(
        &self,
        pipeline: &gst::Pipeline,
        kept: Option<&CaptureRelease>,
        admit: impl Fn() -> Option<T>,
    ) {
        let pending = self.0.lock().clone();
        for removal in pending {
            let Some(_working) = removal.working.try_lock() else {
                continue;
            };
            let Some(_step) = admit() else { return };
            if !removal.detach() {
                continue;
            }
            drop(_step);
            if removal.close(pipeline, kept, &admit) {
                self.0.lock().retain(|r| !Arc::ptr_eq(r, &removal));
            }
        }
    }

    pub(in crate::engine) fn quiescent(&self) -> bool {
        let pending = self.0.lock().clone();
        pending
            .iter()
            .all(|r| try_stream(&r.leg.sink_pad, || ()).is_some())
    }

    // A genuine re-add can be the very next registry snapshot. Give a push
    // woken by the old sink's flush one supervision slice to return. No lock,
    // native opening, engine reference or permission to unlink crosses this
    // wait. A blocked downstream consumer just leaves the old open in custody.
    fn handoff(&self, present: &[DiscoveredDevice]) {
        let due = Instant::now() + std::time::Duration::from_millis(20);
        let pending = self.0.lock().clone();
        for r in pending {
            if present.iter().any(|d| d.id == r.leg.id) {
                let idle = r.idle.lock().take();
                if let Some(idle) = idle {
                    let _ = idle.recv_timeout(due.saturating_duration_since(Instant::now()));
                }
            }
        }
    }

    pub(in crate::engine) fn after_null(&self, pipeline: &gst::Pipeline) -> bool {
        self.service(pipeline, None, || Some(()));
        self.0.lock().is_empty()
    }
}

impl Removal {
    fn detach(&self) -> bool {
        let pad = &self.leg.sink_pad;
        // Selecting a successor cancels *its* clock, not the old sink's.
        // Only the permanently retired, now inactive sink consumes this
        // nonserialized event locally. Never send it toward the live tail.
        if let Some(switch) = pad.parent_element() {
            if switch.current_state() == gst::State::Playing {
                let active = switch
                    .property_value("active-pad")
                    .get::<Option<gst::Pad>>()
                    .ok()
                    .flatten();
                if active.as_ref().is_none_or(|selected| selected == pad) {
                    return false;
                }
                self.flushing.call_once(|| {
                    if let Some(peer) = pad.peer() {
                        let (send, done) = std::sync::mpsc::sync_channel(1);
                        *self.idle.lock() = Some(done);
                        peer.add_probe(gst::PadProbeType::IDLE, move |_, _| {
                            let _ = send.try_send(());
                            gst::PadProbeReturn::Remove
                        });
                    }
                    pad.send_event(gst::event::FlushStart::new());
                });
            }
        }
        try_stream(pad, || {
            let Some(target) = pad.parent_element() else {
                return !pad.is_linked();
            };
            if let Some(peer) = pad.peer() {
                if peer.parent_element().as_ref() != self.leg.elements.last()
                    || peer.unlink(pad).is_err()
                {
                    return false;
                }
            }
            if pad.set_active(false).is_err() {
                return false;
            }
            target.release_request_pad(pad);
            pad.parent().is_none()
        }) == Some(true)
    }

    fn close<T>(
        &self,
        pipeline: &gst::Pipeline,
        kept: Option<&CaptureRelease>,
        admit: &impl Fn() -> Option<T>,
    ) -> bool {
        for element in self.leg.elements.iter().rev() {
            let Some(_step) = admit() else { return false };
            if element.parent().is_none() {
                continue;
            }
            element.set_locked_state(true);
            if let Some(owner) = kept {
                owner.close(element);
            } else if element.set_state(gst::State::Null).is_err()
                || !matches!(
                    element.state(gst::ClockTime::ZERO),
                    (Ok(_), gst::State::Null, gst::State::VoidPending)
                )
            {
                element.set_locked_state(false);
                return false;
            }
            if pipeline.remove(element).is_err() || element.parent().is_some() {
                return false;
            }
        }
        true
    }
}

impl Engine {
    pub(super) fn retry_removals(&self, present: &[DiscoveredDevice]) {
        let prior = {
            let inner = self.inner.lock();
            if inner.change_in_flight || inner.operator_stop_matched() {
                return;
            }
            let Some(s) = inner.session.as_ref() else {
                return;
            };
            s.picture.removals.clone()
        };
        prior.handoff(present);
        let (pipeline, removals, _registration) = {
            let inner = self.inner.lock();
            if inner.change_in_flight || inner.operator_stop_matched() {
                return;
            }
            let Some(session) = inner.session.as_ref() else {
                return;
            };
            let removals = &session.picture.removals;
            if removals.0.lock().is_empty() {
                return;
            }
            let Some(job) = session.native.steps().open() else {
                return;
            };
            (session.pipeline.clone(), removals.clone(), job)
        };
        removals.service(&pipeline, Some(&self.kept_capture), || {
            crate::engine::composition::admit_edit_step(
                &self.inner.lock(),
                &pipeline,
                CutIn::Camera,
            )
            .ok()
        });
    }
}
