//! Only a buffer from this open, selected for an emitted composite, proves the inset.
use super::{Engine, StagedSecondary, START_PROBE_TIMEOUT};
use gstreamer as gst;
use gstreamer_base::{prelude::*, Aggregator, AggregatorPad};
use parking_lot::Mutex;
use std::sync::{mpsc, Arc};
use std::time::Instant;

#[derive(Default)]
struct Selection {
    // Keep references, not just addresses: a pool can reuse the old inset's buffer.
    recent: std::collections::VecDeque<gst::Buffer>,
    selected: Option<gst::ClockTime>,
}

impl Selection {
    fn owns_picture(&self, buffer: &gst::BufferRef) -> bool {
        buffer.size() != 0
            && !buffer.flags().intersects(
                gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY,
            )
            && self
                .recent
                .iter()
                .any(|own| own.as_ptr() == buffer.as_ptr())
    }
}

const REPEAT: &str = "max-last-buffer-repeat";

// With unlimited repeat GstVideoAggregator forgets the sample's end time
// on the first missed push. Keep that time while the prior leg is parked,
// so a later discovery loss can expire the retained picture immediately.
pub(super) struct Repeat(gst::Pad, u64);

impl Repeat {
    pub(super) fn park(pad: &gst::Pad) -> Option<Self> {
        pad.find_property(REPEAT)?;
        let previous = pad.property::<u64>(REPEAT);
        if previous == u64::MAX {
            pad.set_property(REPEAT, gst::ClockTime::MAX.nseconds());
        }
        Some(Self(pad.clone(), previous))
    }
}

impl Drop for Repeat {
    fn drop(&mut self) {
        self.0.set_property(REPEAT, self.1);
    }
}

pub(super) struct Picture {
    repeat: Option<Repeat>,
    input: gst::Pad,
    input_probe: Option<gst::PadProbeId>,
    output: gst::Pad,
    output_probe: Option<gst::PadProbeId>,
    compositor: Aggregator,
    inset: AggregatorPad,
    selection: Arc<Mutex<Selection>>,
    handler: Option<gst::glib::SignalHandlerId>,
    emitted: bool,
    seen: mpsc::Receiver<()>,
}

impl Picture {
    pub(super) fn arm(sink: &gst::Pad, repeat: Option<Repeat>) -> Option<Self> {
        let compositor = sink.parent_element()?.downcast::<Aggregator>().ok()?;
        let inset = sink.clone().downcast::<AggregatorPad>().ok()?;
        let input = sink.peer()?;
        let output = compositor.static_pad("src")?;
        let selection = Arc::new(Mutex::new(Selection::default()));
        let incoming = selection.clone();
        let input_probe = input.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                let mut frame = incoming.lock();
                if frame.recent.len() == 3 {
                    frame.recent.pop_front();
                }
                frame.recent.push_back(buffer.clone());
            }
            gst::PadProbeReturn::Ok
        })?;
        let (sent, seen) = mpsc::sync_channel(1);
        let outgoing = selection.clone();
        let Some(output_probe) = output.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let pts = info.buffer().and_then(|b| b.pts());
            if pts.is_some() && pts == outgoing.lock().selected {
                let _ = sent.try_send(());
            }
            gst::PadProbeReturn::Ok
        }) else {
            input.remove_probe(input_probe);
            return None;
        };
        let emitted = compositor.emits_signals();
        compositor.set_emit_signals(true);
        Some(Self {
            repeat,
            input,
            input_probe: Some(input_probe),
            output,
            output_probe: Some(output_probe),
            compositor,
            inset,
            selection,
            handler: None,
            emitted,
            seen,
        })
    }

    // Connect only after the last setter. Neither an earlier output nor a
    // selection already in flight can leave a timestamp for this handler.
    fn layout_written(&mut self, visible: bool) {
        let inset = self.inset.clone();
        let selection = self.selection.clone();
        let handler = self
            .compositor
            .connect_samples_selected(move |element, _, pts, _, _, _| {
                let sample = element.peek_next_sample(&inset);
                let buffer = sample.as_ref().and_then(|s| s.buffer());
                // The device blends with eight-bit opacity. An explicitly hidden
                // inset still needs its own sample, not a nonzero blend.
                let drawn = !visible
                    || inset
                        .find_property("alpha")
                        .is_some_and(|_| (inset.property::<f64>("alpha") * 255.0).round() > 0.0);
                let mut frame = selection.lock();
                frame.selected =
                    pts.filter(|_| drawn && buffer.is_some_and(|b| frame.owns_picture(b)));
            });
        self.handler = Some(handler);
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.compositor.disconnect(handler);
        }
        self.compositor.set_emit_signals(self.emitted);
        if let Some(id) = self.input_probe.take() {
            self.input.remove_probe(id);
        }
        if let Some(id) = self.output_probe.take() {
            self.output.remove_probe(id);
        }
    }
}

impl StagedSecondary {
    pub(in crate::engine) fn wait_for_picture(
        &mut self,
        engine: &Engine,
        attempt: &str,
        visible: bool,
    ) -> Result<(), String> {
        let picture = self.picture.take();
        if !self.needs_picture {
            return Ok(());
        }
        let Some(mut picture) = picture else {
            return Err("inset output cannot be observed".into());
        };
        let until = Instant::now() + START_PROBE_TIMEOUT;
        picture.layout_written(visible);
        loop {
            let loss = {
                let inner = engine.inner.lock();
                if !inner.stop_ledger.change.is_open(attempt) {
                    return Err("stopped".into());
                }
                self.reused
                    && !self.previous_lost
                    && inner.session.as_ref().is_some_and(|session| {
                        session.pipeline == self.job.pipeline
                            && session.session_id == self.job.session_id
                            && crate::engine::rate_adapt::capture_loss_observed(
                                engine,
                                session,
                                &self.job.route_id,
                            )
                    })
            };
            if loss {
                self.previous_lost = true;
                if let Some(repeat) = &picture.repeat {
                    repeat.0.set_property(REPEAT, 0_u64);
                }
            }
            if self.open.lost() {
                return Err("inset camera failed before its first picture".into());
            }
            if self.disappeared(engine) {
                return Err("inset camera disappeared before install".into());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("inset camera did not deliver a composed picture in time".into());
            }
            match picture.seen.recv_timeout(left.min(super::super::SLICE)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("inset output stopped".into())
                }
            }
        }
        if crate::engine::held_devices::attachment_moved(&self.job.device)
            || self.disappeared(engine)
        {
            return Err("inset camera disappeared before install".into());
        }
        Ok(())
    }

    fn disappeared(&self, engine: &Engine) -> bool {
        // A libuvc open hides its own node. Check the physical attachment
        // after the picture, outside the engine lock, rather than requiring a row.
        let camera = &self.job.device;
        engine
            .device_registry
            .try_lock()
            .is_ok_and(|devices| match devices.get(&camera.id) {
                Some(row) => crate::engine::held_devices::another_camera(row, camera),
                None => camera.usb_attachment.is_none(),
            })
    }
}
