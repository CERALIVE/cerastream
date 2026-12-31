use super::*;

pub(in crate::engine) struct Progress {
    last: Option<(gst::ClockTime, Instant)>,
    /// When the second picture came of those that have followed each other without a pause.
    since: Option<Instant>,
    window: Duration,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            last: None,
            since: None,
            window: Duration::from_millis(200),
        }
    }
}

impl Progress {
    pub(in crate::engine) fn note(&mut self, time: gst::ClockTime, now: Instant, window: Duration) {
        let goes_on = self.last.is_some_and(|(previous, at)| {
            time > previous
                && now
                    .checked_duration_since(at)
                    .is_some_and(|gap| gap <= window)
        });
        self.since = goes_on.then(|| self.since.unwrap_or(now));
        self.last = Some((time, now));
        self.window = window;
    }

    pub(in crate::engine) fn fresh(&self, now: Instant) -> bool {
        self.since.is_some()
            && self
                .last
                .is_some_and(|(_, at)| now.saturating_duration_since(at) <= self.window)
    }
}

pub(in crate::engine) fn timing(
    pad: &gst::Pad,
    b: &gst::BufferRef,
) -> Option<(gst::ClockTime, Duration)> {
    if b.size() == 0
        || b.flags().intersects(
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY,
        )
    {
        return None;
    }
    let segment = pad.sticky_event::<gst::event::Segment>(0)?;
    let time = segment
        .segment()
        .downcast_ref::<gst::ClockTime>()?
        .to_running_time(b.pts()?)?;
    let caps = pad.current_caps()?;
    let fps = caps.structure(0)?.get::<gst::Fraction>("framerate").ok()?;
    if fps.numer() <= 0 || fps.denom() <= 0 {
        return None;
    }
    let gap = Duration::from_secs_f64(3.0 * f64::from(fps.denom()) / f64::from(fps.numer()));
    Some((time, gap.max(Duration::from_millis(200))))
}

impl Watch {
    /// The graph has opened the camera `id`, and gets its pictures from the end of `leg`. Only what it sends
    /// then counts: no repeats, and nothing that waited somewhere for more than a second.
    pub(in crate::engine) fn opened(&self, id: &str, leg: &[gst::Element]) {
        let Some(pad) = leg.last().and_then(|tail| tail.static_pad("sink")) else {
            return;
        };
        let pictures = Arc::<Mutex<Progress>>::default();
        self.cameras
            .lock()
            .insert(id.to_owned(), Arc::clone(&pictures));
        let on_time = |pad: &gst::Pad, time: gst::ClockTime| {
            let now = pad.parent_element()?.current_running_time()?;
            Some(now.nseconds().abs_diff(time.nseconds()) <= gst::ClockTime::SECOND.nseconds())
        };
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let own = info.buffer().and_then(|b| timing(pad, b));
            if let Some((time, window)) = own.filter(|(time, _)| on_time(pad, *time) == Some(true))
            {
                pictures.lock().note(time, Instant::now(), window);
            }
            gst::PadProbeReturn::Ok
        });
    }

    /// Since when the camera `id` has sent pictures without a pause, if it does now.
    pub(in crate::engine) fn plays_since(&self, id: &str) -> Option<Instant> {
        let cameras = self.cameras.lock();
        let own = cameras.get(id)?.lock();
        own.since.filter(|_| own.fresh(Instant::now()))
    }

    pub(super) fn observe_input(
        self: &Arc<Self>,
        open: Open,
        children: &[gst::Element],
    ) -> Result<(), EngineError> {
        let Some(pad) = children.last().and_then(|e| e.static_pad("sink")) else {
            return Ok(());
        };
        let graph = self.clone();
        let mask = gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH;
        pad.add_probe(mask, move |pad, info| {
            if !graph.observing.load(Ordering::Acquire) {
                return gst::PadProbeReturn::Remove;
            }
            match info.event().map(|e| e.type_()) {
                Some(gst::EventType::Eos) => {
                    // Capture EOS becomes a read error on the queue's other
                    // side. A send while EOS is queued came after this loss.
                    let mut state = graph.state.lock();
                    let sent = state.sent();
                    if let Some(input) = state.inputs.get_mut(&open) {
                        input.eos_before_send |= !sent;
                        state.log_loss(Some(open), "eos", !sent, state.keep_standby);
                    }
                }
                Some(
                    gst::EventType::Segment
                    | gst::EventType::FlushStart
                    | gst::EventType::FlushStop,
                ) => {
                    if let Some(input) = graph.state.lock().inputs.get_mut(&open) {
                        input.progress = Progress::default();
                        input.eos_before_send = false;
                    }
                }
                _ => {}
            }
            for b in info
                .buffer()
                .map(|b| &**b)
                .into_iter()
                .chain(info.buffer_list().into_iter().flat_map(|l| l.iter()))
            {
                if let Some((time, window)) = timing(pad, b) {
                    if let Some(input) = graph.state.lock().inputs.get_mut(&open) {
                        input.progress.note(time, Instant::now(), window);
                    }
                }
            }
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(|| invalid("cannot observe warming input"))?;
        Ok(())
    }

    pub(in crate::engine) fn fresh(&self, pad: &gst::Pad, now: Instant) -> bool {
        let Some(open) = self.token(pad) else {
            return false;
        };
        self.state
            .lock()
            .inputs
            .get(&open)
            .is_some_and(|i| i.failed.is_none() && i.progress.fresh(now))
    }
}

impl State {
    pub(in crate::engine) fn stalled(&self, now: Instant) -> bool {
        let Some(input) = self.selected.and_then(|o| self.inputs.get(&o)) else {
            return false;
        };
        // The original pick has the whole startup window for its first frame.
        self.crossing
            .or(self.switched_at.filter(|_| self.settling))
            .is_some_and(|t| now.saturating_duration_since(t) > input.progress.window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eligibility_requires_two_recent_increasing_times() {
        let mut p = Progress::default();
        let t = Instant::now();
        let h = Duration::from_millis(200);
        p.note(gst::ClockTime::ZERO, t, h);
        assert!(!p.fresh(t));
        p.note(gst::ClockTime::ZERO, t + h, h);
        assert!(!p.fresh(t + h));
        p.note(gst::ClockTime::MSECOND, t + h + h, h);
        assert!(p.fresh(t + h * 3));
        assert!(!p.fresh(t + h * 3 + Duration::from_nanos(1)));
    }
}
