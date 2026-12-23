//! Rejoin in program running time. Waking the two selectors together does
//! not synchronize the timestamps of the buffers they have been holding.
use super::*;

#[derive(Default)]
enum Phase {
    #[default]
    Live,
    Black,
    Selected,
    Joining {
        at: gst::ClockTime,
        video: bool,
        audio: bool,
    },
}

#[derive(Default)]
pub(super) struct ReturnCut {
    phase: Phase,
    silent_until: gst::ClockTime,
    queued: Option<Instant>,
}

impl ReturnCut {
    pub(super) fn close(&mut self) {
        self.phase = Phase::Black;
        self.silent_until = gst::ClockTime::ZERO;
    }

    pub(super) fn cancel(&mut self) {
        self.phase = Phase::Live;
    }

    pub(super) fn arm(&mut self) {
        self.phase = Phase::Selected;
    }

    pub(super) fn reset_reader(&mut self) {
        self.queued = None;
        if !matches!(self.phase, Phase::Live) {
            self.close();
        }
    }

    // Only fresh PCM backed up behind the selector's clock wait warrants
    // additional time. An empty or abandoned queue must not delay video.
    pub(super) fn buffered(&self, now: Instant) -> bool {
        self.queued.is_some_and(|last| {
            now.saturating_duration_since(last)
                < Duration::from_millis(cerastream_core::switching::DEFAULT_FAILOVER_TIMEOUT_MS)
        })
    }

    fn picture(&mut self, pts: gst::ClockTime, duration: gst::ClockTime) -> gst::PadProbeReturn {
        if matches!(self.phase, Phase::Selected) {
            // A late sound handover may already have sent silence beyond
            // the held picture. Pick the next frame on the negotiated grid.
            let gap = self.silent_until.saturating_sub(pts);
            let step = duration.nseconds().max(1);
            let extra = (step - gap.nseconds() % step) % step;
            self.phase = Phase::Joining {
                at: pts
                    .max(self.silent_until)
                    .saturating_add(gst::ClockTime::from_nseconds(extra)),
                video: false,
                audio: false,
            };
        }
        if let Phase::Joining { at, video, audio } = &mut self.phase {
            // Fractional frame periods round differently on adjacent frames.
            if pts.saturating_add(gst::ClockTime::from_useconds(1)) < *at {
                return gst::PadProbeReturn::Drop;
            }
            *video = true;
            if *audio {
                self.phase = Phase::Live;
            }
        }
        gst::PadProbeReturn::Ok
    }

    fn mute(&mut self, pts: gst::ClockTime, duration: gst::ClockTime) -> gst::ClockTime {
        match &mut self.phase {
            Phase::Live => gst::ClockTime::ZERO,
            Phase::Black | Phase::Selected => {
                self.silent_until = self.silent_until.max(pts.saturating_add(duration));
                duration
            }
            Phase::Joining { at, video, audio } => {
                let prefix = at.saturating_sub(pts).min(duration);
                if prefix < duration {
                    *audio = true;
                    if *video {
                        self.phase = Phase::Live;
                    }
                }
                prefix
            }
        }
    }
}

pub(super) fn stream(pad: &gst::Pad) -> Option<gst::Seqnum> {
    Some(pad.sticky_event::<gst::event::StreamStart>(0)?.seqnum())
}

fn timing(
    pad: &gst::Pad,
    info: &gst::PadProbeInfo<'_>,
) -> Option<(gst::ClockTime, gst::ClockTime)> {
    let buffer = info.buffer()?;
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
    Some((segment.to_running_time(buffer.pts()?)?, buffer.duration()?))
}

fn pads(switch: &gst::Element) -> Result<(gst::Pad, gst::Pad), EngineError> {
    let input = switch
        .sink_pads()
        .into_iter()
        .find(|pad| pad.property::<u32>("priority") == 0)
        .ok_or_else(|| EngineError::Internal("SRT switch has no publisher pad".into()))?;
    let output = switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("SRT switch has no output".into()))?;
    Ok((input, output))
}

pub(super) fn watch_video(switch: &gst::Element, flow: &Arc<VideoFlow>) -> Result<(), EngineError> {
    let (input, output) = pads(switch)?;
    let publisher = input.downgrade();
    let flow = Arc::clone(flow);
    output.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let mut cut = flow.cut.lock();
        if matches!(cut.phase, Phase::Live | Phase::Black) {
            return gst::PadProbeReturn::Ok;
        }
        if stream(pad).is_some_and(|seq| publisher.upgrade().as_ref().and_then(stream) == Some(seq))
        {
            if let Some((pts, duration)) = timing(pad, info) {
                return cut.picture(pts, duration);
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

pub(super) fn watch_sound(
    switch: &gst::Element,
    flow: &Arc<VideoFlow>,
    budget: Duration,
) -> Result<(), EngineError> {
    let (sound, output) = pads(switch)?;
    let queue = sound
        .peer()
        .and_then(|pad| pad.parent_element())
        .and_then(|q| q.static_pad("sink"))
        .ok_or_else(|| EngineError::Internal("SRT audio has no input queue".into()))?;
    let incoming = Arc::clone(flow);
    queue.add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
        if incoming.pending_sound.lock().is_some() {
            let buffered = pad
                .parent_element()
                .is_some_and(|q| q.property::<u32>("current-level-buffers") > 0);
            incoming.cut.lock().queued = buffered.then(Instant::now);
        }
        gst::PadProbeReturn::Ok
    });
    let input = Arc::clone(flow);
    sound.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(event) = info
            .event()
            .filter(|e| e.type_() == gst::EventType::StreamStart)
        {
            *input.pending_sound.lock() = Some((event.seqnum(), budget));
        }
        gst::PadProbeReturn::Ok
    });
    let flow = Arc::clone(flow);
    output.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let ready = {
            let mut pending = flow.pending_sound.lock();
            pending
                .take_if(|(seq, _)| stream(pad) == Some(*seq))
                .is_some()
        };
        let muted = {
            let mut cut = flow.cut.lock();
            if matches!(cut.phase, Phase::Live) {
                gst::ClockTime::ZERO
            } else if let Some((pts, duration)) = timing(pad, info) {
                cut.mute(pts, duration)
            } else {
                gst::ClockTime::MAX
            }
        };
        if ready {
            if let Some(switch) = pad.parent_element() {
                let message =
                    gst::message::Element::builder(gst::Structure::new_empty(SOUND_READY))
                        .src(pad)
                        .build();
                let _result = switch.post_message(message);
            }
        }
        if muted != gst::ClockTime::ZERO {
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Drop;
            };
            let Ok(mut samples) = buffer.make_mut().map_writable() else {
                return gst::PadProbeReturn::Drop;
            };
            // The embedded legs are normalized to interleaved S16LE stereo at 48 kHz.
            let frames = muted
                .nseconds()
                .saturating_mul(48_000)
                .div_ceil(1_000_000_000);
            let count = usize::try_from(frames)
                .unwrap_or(usize::MAX)
                .min(samples.len() / 4);
            samples[..count * 4].fill(0);
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> gst::ClockTime {
        gst::ClockTime::from_mseconds(value)
    }

    #[test]
    fn early_audio_is_silent_up_to_the_sample_crossing_the_picture() {
        let mut cut = ReturnCut::default();
        cut.close();
        assert_eq!(cut.mute(ms(20), ms(20)), ms(20));
        cut.arm();
        assert_eq!(cut.mute(ms(200), ms(20)), ms(20));
        assert_eq!(cut.picture(ms(310), ms(40)), gst::PadProbeReturn::Ok);
        assert_eq!(cut.mute(ms(280), ms(20)), ms(20));
        assert_eq!(cut.mute(ms(300), ms(20)), ms(10));
        assert!(matches!(cut.phase, Phase::Live));
    }

    #[test]
    fn late_audio_skips_old_pictures_and_a_second_loss_cancels_the_cut() {
        let mut cut = ReturnCut::default();
        cut.close();
        cut.arm();
        assert_eq!(cut.mute(ms(111), ms(20)), ms(20));
        assert_eq!(cut.picture(ms(80), ms(40)), gst::PadProbeReturn::Drop);
        assert_eq!(cut.picture(ms(120), ms(40)), gst::PadProbeReturn::Drop);
        assert_eq!(cut.mute(ms(151), ms(20)), ms(9));
        cut.close();
        cut.reset_reader();
        assert_eq!(cut.mute(ms(180), ms(20)), ms(20));
        cut.arm();
        assert_eq!(cut.picture(ms(250), ms(40)), gst::PadProbeReturn::Ok);
        assert_eq!(cut.mute(ms(240), ms(20)), ms(10));
        assert!(matches!(cut.phase, Phase::Live));
    }
}
