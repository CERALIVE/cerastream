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

/// Whether `switch` passes on what `pad` gets: it shows that input, or none yet.
fn shows(switch: &gst::Element, pad: &gst::Pad) -> bool {
    let active = switch
        .property_value("active-pad")
        .get::<Option<gst::Pad>>()
        .ok()
        .flatten();
    active.as_ref().is_none_or(|selected| selected == pad)
}

/// Whether no push is under way in an input of the switch. One that waits, or that a full
/// output holds, keeps the input busy.
pub(in crate::engine) fn idle(pad: &gst::Pad) -> bool {
    try_stream(pad, || ()).is_some()
}

/// Close an input of the switch without ever waiting for the frame in it. `false` while the
/// switch still shows that input, or a frame is still in there.
///
/// The flush ends that frame's wait. GStreamer refuses one on a pad that is flushing already,
/// so the flag goes first: a frame on its way in at the last flush began to wait only after
/// it, and nothing else would end that.
pub(in crate::engine) fn close_off_air(pad: &gst::Pad) -> bool {
    if pad.mode() == gst::PadMode::None {
        return true;
    }
    if pad
        .parent_element()
        .is_none_or(|switch| shows(&switch, pad))
    {
        return false;
    }
    pad.unset_pad_flags(gst::PadFlags::FLUSHING);
    pad.send_event(gst::event::FlushStart::new());
    try_stream(pad, || pad.set_active(false).is_ok()) == Some(true)
}

struct Removal {
    leg: Leg,
    identity: Option<String>,
    working: Mutex<()>,
    idle: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    flushing: std::sync::Once,
}

/// The ID and identity of each camera that an edit closes by itself, as one of a layout.
type Closing = Arc<Mutex<Vec<(String, Option<String>)>>>;

#[derive(Clone, Default)]
pub(in crate::engine) struct Removals(Arc<Mutex<Vec<Arc<Removal>>>>, Closing);

/// One of them, until its edit is over. The release owner holds it from then on if it did not close.
pub(super) struct ClosingCamera(Closing, (String, Option<String>));

impl Drop for ClosingCamera {
    fn drop(&mut self) {
        let mut closing = self.0.lock();
        if let Some(own) = closing.iter().position(|own| *own == self.1) {
            closing.swap_remove(own);
        }
    }
}

impl Removals {
    pub(super) fn closing(&self, id: &str, identity: &Option<String>) -> ClosingCamera {
        let own = (id.to_owned(), identity.clone());
        self.1.lock().push(own.clone());
        ClosingCamera(self.1.clone(), own)
    }

    pub(super) fn keep(&self, leg: Leg, identity: Option<String>) {
        self.0.lock().push(Arc::new(Removal {
            leg,
            identity,
            working: Mutex::new(()),
            idle: Mutex::default(),
            flushing: std::sync::Once::new(),
        }));
    }

    /// Whether `id` is being removed. No pass opens it until that is over, and that is no failed try.
    pub(in crate::engine) fn holds(&self, id: &str) -> bool {
        self.0.lock().iter().any(|r| r.leg.id == id) || self.1.lock().iter().any(|own| own.0 == id)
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
        pending.iter().all(|r| idle(&r.leg.sink_pad))
    }

    // A genuine re-add can be the very next registry snapshot. Give a push
    // woken by the old sink's flush one supervision slice to return. No lock,
    // native opening, engine reference or permission to unlink crosses this
    // wait. A blocked downstream consumer just leaves the old open in custody.
    fn handoff<T>(&self, present: &[DiscoveredDevice], admit: impl Fn() -> Option<T>) {
        let due = Instant::now() + std::time::Duration::from_millis(20);
        let pending = self.0.lock().clone();
        for r in pending {
            // The same route can return under a new node before its old
            // push unwinds. Match both forms of return that plan_rejoins uses.
            if present.iter().any(|d| {
                d.id == r.leg.id || r.identity.is_some() && stable_identity(d) == r.identity
            }) {
                // A provisional graph queued custody without touching the
                // native pad. Arm its idle signal before the first live wait.
                if !r.flushing.is_completed() {
                    let Some(_working) = r.working.try_lock() else {
                        continue;
                    };
                    let Some(_step) = admit() else { return };
                    if !r.wake_inactive() {
                        continue;
                    }
                }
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
    fn wake_inactive(&self) -> bool {
        let pad = &self.leg.sink_pad;
        // Selecting a successor cancels *its* clock, not the old sink's.
        // Only the permanently retired, now inactive sink consumes this
        // nonserialized event locally. Never send it toward the live tail.
        if let Some(switch) = pad.parent_element() {
            if switch.current_state() == gst::State::Playing {
                if shows(&switch, pad) {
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
        true
    }

    fn detach(&self) -> bool {
        if !self.wake_inactive() {
            return false;
        }
        let pad = &self.leg.sink_pad;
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
                owner.identify(element, &self.identity);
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
    /// Test seam: [`Self::capture_rebind_tick`], run again while the old connection of a listed
    /// camera is still closing, as supervision does. A pass skips a returning camera until then.
    /// The pass that finds it closed is the last one, and has to bring the camera back. A camera
    /// that is gone is not waited for, so its loss stays one pass.
    #[cfg(test)]
    pub(in crate::engine) fn settled_rebind_tick(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.capture_rebind_tick();
            let present = capture_video_devices(&self.device_registry_guard());
            let (present, _) = self.returning_cameras(present);
            let returning = |id: &str, identity: &Option<String>| {
                let own =
                    |d: &DiscoveredDevice| identity.is_some() && stable_identity(d) == *identity;
                present.iter().any(|d| d.id == id || own(d))
            };
            let closing = {
                let inner = self.inner.lock();
                let removals = inner.session.as_ref().map(|s| s.picture.removals.clone());
                removals.is_some_and(|Removals(kept, closing)| {
                    let mut kept = kept.lock().clone().into_iter();
                    kept.any(|r| returning(&r.leg.id, &r.identity))
                        || closing.lock().iter().any(|(id, own)| returning(id, own))
                })
            };
            if !closing {
                return;
            }
            assert!(Instant::now() < deadline, "an old connection never closed");
            std::thread::yield_now();
        }
    }

    pub(super) fn retry_removals(&self, present: &[DiscoveredDevice]) {
        let (pipeline, removals) = {
            let inner = self.inner.lock();
            if inner.change_in_flight || inner.operator_stop_matched() {
                return;
            }
            let Some(s) = inner.session.as_ref() else {
                return;
            };
            let removals = &s.picture.removals;
            if removals.0.lock().is_empty() {
                return;
            }
            (s.pipeline.clone(), removals.clone())
        };
        let admit = || {
            let inner = self.inner.lock();
            if inner.change_in_flight {
                return None;
            }
            crate::engine::composition::admit_edit_step(&inner, &pipeline, CutIn::Camera).ok()
        };
        removals.handoff(present, admit);
        let Some(_registration) = admit() else { return };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::capture_resilience_tests::{streaming_engine, teardown_live_session};
    use cerastream_core::sources::{DeviceRegistry, NullSink};

    #[test]
    fn renumbered_camera_gets_the_same_push_handoff_as_a_same_node_return() {
        gst::init().unwrap();
        let camera = |id: &str| {
            let mut device = DiscoveredDevice::video(id, id);
            device.serial = Some("serial-C".into());
            device
        };
        let rear = DiscoveredDevice::video("rear", "rear");
        let (engine, _) = streaming_engine(vec![camera("front"), rear.clone()]);
        let registry = |devices: Vec<DiscoveredDevice>| {
            let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
            let now = Instant::now();
            for d in devices {
                registry.observe_added(d, now);
            }
            registry.flush(now);
            *engine.device_registry_guard() = registry;
        };
        let (pad, removals) = {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session.arm_picture(false).unwrap();
            session.picture.graph.state.lock().provisional = false;
            (
                session.leg_pad("front").unwrap().clone(),
                session.picture.removals.clone(),
            )
        };
        // Hold the exact retired sink past both registry edges. No camera
        // may open against it. Supply the push receipt independently of
        // wall time and check which return consumes that one-shot signal.
        let tick =
            || std::thread::scope(|s| s.spawn(|| engine.capture_rebind_tick()).join().unwrap());
        let held = pad.stream_lock();
        registry(vec![rear.clone()]);
        tick();
        let old = removals.0.lock()[0].clone();
        let (sent, idle) = std::sync::mpsc::channel();
        sent.send(()).unwrap();
        *old.idle.lock() = Some(idle);
        tick();
        assert!(
            old.idle.lock().is_some(),
            "an unrelated camera spent the handoff"
        );
        registry(vec![rear, camera("moved-c")]);
        tick();
        let consumed = old.idle.lock().is_none();
        assert!(removals.holds("front"));
        assert!(engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .leg_pad("moved-c")
            .is_none());
        drop(held);
        engine.capture_rebind_tick();
        let rejoined = engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .leg_pad("moved-c")
            .is_some();
        teardown_live_session(&engine);
        assert!(rejoined && !removals.holds("front"));
        assert!(
            consumed,
            "moved-c skipped the pending push handoff for serial-C on front"
        );
    }
}
