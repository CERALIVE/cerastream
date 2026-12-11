//! Capture offsets prove loss; the resamplers only see a dense PCM stream.
//! Stock ALSA can recover an XRUN without skipped offsets. We do not infer that loss.

#[path = "delivery_clock.rs"]
mod delivery_clock;

use std::collections::VecDeque;
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_audio::AudioInfo;
use parking_lot::Mutex;

use self::delivery_clock::DeliveryClock;

pub(super) const PROGRAM_RATE: u64 = 48_000;
pub(super) const PROGRAM_BPF: usize = 8;

pub(super) fn duration(frames: u64, rate: u64) -> gst::ClockTime {
    let ns = (u128::from(frames) * 1_000_000_000 + u128::from(rate / 2)) / u128::from(rate);
    gst::ClockTime::from_nseconds(ns.min(u128::from(gst::ClockTime::MAX.nseconds())) as u64)
}

fn frames(time: gst::ClockTime, rate: u64) -> u64 {
    ((u128::from(time.nseconds()) * u128::from(rate) + 500_000_000) / 1_000_000_000)
        .try_into()
        .unwrap_or(u64::MAX)
}

fn segment_start(segment: &gst::Segment) -> Option<gst::ClockTime> {
    segment.downcast_ref::<gst::ClockTime>()?.start()
}

#[derive(Default)]
struct CaptureClock {
    info: Option<AudioInfo>,
    end: Option<u64>,
    next: u64,
    start: gst::ClockTime,
    remainder: u64,
}

impl CaptureClock {
    fn event(&mut self, event: &gst::EventRef) -> bool {
        match event.view() {
            gst::EventView::Caps(caps) => {
                let info = AudioInfo::from_caps(caps.caps()).ok();
                let old_rate = self.info.as_ref().map(AudioInfo::rate);
                let new_rate = info.as_ref().map(AudioInfo::rate);
                if old_rate != new_rate {
                    let last = old_rate.map_or(self.start, |rate| duration(self.next, rate.into()));
                    self.start = self.start.max(last);
                    self.next = new_rate.map_or(0, |rate| frames(self.start, rate.into()));
                    self.end = None;
                    self.remainder = u64::from(new_rate.unwrap_or(0)) / 2;
                }
                self.info = info;
                old_rate != new_rate
            }
            gst::EventView::Segment(segment) => {
                self.end = None;
                if let Some(start) = segment_start(segment.segment()) {
                    self.start = start;
                    if let Some(info) = &self.info {
                        let rate = u64::from(info.rate());
                        let pos = frames(start, rate);
                        self.next = self.next.max(pos + u64::from(duration(pos, rate) < start));
                    }
                }
                true
            }
            gst::EventView::StreamStart(_) | gst::EventView::FlushStop(_) => {
                self.end = None;
                true
            }
            _ => false,
        }
    }

    fn packet(
        &mut self,
        buffer: &mut gst::BufferRef,
    ) -> Option<(gst::ClockTime, Option<gst::ClockTime>)> {
        let info = self.info.as_ref()?;
        let rate = u64::from(info.rate());
        let count = u64::try_from(buffer.size() / info.bpf() as usize).ok()?;
        let (offset, end) = (buffer.offset(), buffer.offset_end());
        let valid = offset < end && end != gst::format::Buffers::OFFSET_NONE;
        let prior = std::mem::replace(&mut self.end, valid.then_some(end));
        let missing = prior
            .filter(|_| valid && buffer.flags().contains(gst::BufferFlags::DISCONT))
            .and_then(|prior| offset.checked_sub(prior))
            .filter(|missing| *missing != 0);
        let gap = missing.map(|missing| {
            let amount = u128::from(missing) * 1_000_000_000 + u128::from(self.remainder);
            self.remainder = (amount % u128::from(rate)) as u64;
            buffer.unset_flags(gst::BufferFlags::DISCONT);
            gst::ClockTime::from_nseconds(
                (amount / u128::from(rate)).min(u128::from(gst::ClockTime::MAX.nseconds())) as u64,
            )
        });
        // Do not feed sparse ALSA timestamps to either filter.
        let pts = duration(self.next, rate);
        buffer.set_offset(self.next);
        self.next += count;
        buffer.set_offset_end(self.next);
        buffer.set_pts(pts);
        buffer.set_dts(gst::ClockTime::NONE);
        buffer.set_duration(duration(self.next, rate) - pts);
        Some((duration(count, rate), gap))
    }
}

#[derive(Default)]
struct CompensationClock {
    rate: Option<u64>,
    base: gst::ClockTime,
    samples: u64,
}

impl CompensationClock {
    fn now(&self) -> gst::ClockTime {
        self.base
            + self
                .rate
                .map_or(gst::ClockTime::ZERO, |rate| duration(self.samples, rate))
    }

    fn event(&mut self, event: &gst::EventRef) {
        match event.view() {
            gst::EventView::Caps(caps) => {
                let rate = caps
                    .caps()
                    .structure(0)
                    .and_then(|s| u64::try_from(s.get::<i32>("rate").ok()?).ok())
                    .filter(|rate| *rate != 0);
                if rate != self.rate {
                    self.base = self.now();
                    self.samples = 0;
                    self.rate = rate;
                }
            }
            gst::EventView::Segment(segment) => {
                if let Some(start) = segment_start(segment.segment()) {
                    self.base = self.now().max(start);
                    self.samples = 0;
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub(super) struct LossTiming {
    capture: CaptureClock,
    comp: CompensationClock,
    normalized: VecDeque<(u64, gst::ClockTime)>,
    output: VecDeque<(gst::ClockTime, gst::ClockTime)>,
    origin: Option<gst::ClockTime>,
    delivery: DeliveryClock,
}

impl LossTiming {
    fn capture(&mut self, now: gst::ClockTime, buffer: &mut gst::BufferRef) {
        if let Some((length, gap)) = self.capture.packet(buffer) {
            self.delivery.observe(now, length, gap.is_some());
            self.origin
                .get_or_insert_with(|| now.saturating_sub(length));
            if let (Some(gap), Some(pts)) = (gap, buffer.pts()) {
                self.normalized.push_back((frames(pts, PROGRAM_RATE), gap));
            }
        }
    }

    fn compensate(&mut self, buffer: &mut gst::BufferRef) {
        let Some(rate) = self.comp.rate else { return };
        let offset = buffer.offset();
        let length = (buffer.size() / PROGRAM_BPF) as u64;
        while let Some(&(position, gap)) = self.normalized.front() {
            if position >= offset.saturating_add(length) {
                break;
            }
            let position = position.saturating_sub(offset);
            let pts = self.comp.base + duration(self.comp.samples + position, rate);
            self.output.push_back((pts, gap));
            self.normalized.pop_front();
        }
        let pts = self.comp.now();
        self.comp.samples += length;
        buffer.set_pts(pts);
        buffer.set_dts(gst::ClockTime::NONE);
        buffer.set_duration(self.comp.now() - pts);
    }

    pub(super) fn origin(&self) -> Option<gst::ClockTime> {
        self.origin
    }

    pub(super) fn clock_without_loss(&self, now: gst::ClockTime) -> gst::ClockTime {
        self.delivery.translate(now)
    }

    pub(super) fn next_gap(
        &mut self,
        pts: gst::ClockTime,
        count: u64,
    ) -> Option<(u64, gst::ClockTime)> {
        let &(at, gap) = self.output.front()?;
        let position = frames(at.saturating_sub(pts), PROGRAM_RATE);
        if position >= count {
            return None;
        }
        self.output.pop_front();
        Some((position, gap))
    }
}

pub(super) fn track(
    source: &gst::Element,
    rate: &gst::Element,
) -> Result<Arc<Mutex<LossTiming>>, EngineError> {
    let loss = Arc::new(Mutex::new(LossTiming::default()));
    let capture = Arc::clone(&loss);
    source
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA capture has no src pad".into()))?
        .add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH,
            move |pad, info| {
                if let Some(event) = info.event() {
                    let mut timing = capture.lock();
                    if timing.capture.event(event) {
                        timing.delivery.reset_cadence();
                    }
                } else if let Some(buffer) = info.buffer_mut() {
                    let Some(source) = pad.parent_element() else {
                        return gst::PadProbeReturn::Remove;
                    };
                    let Some(now) = source.current_running_time() else {
                        gst::element_error!(
                            source,
                            gst::StreamError::Failed,
                            ("ALSA capture has no program clock")
                        );
                        return gst::PadProbeReturn::Drop;
                    };
                    capture.lock().capture(now, buffer.make_mut());
                }
                gst::PadProbeReturn::Ok
            },
        );
    let compensate = Arc::clone(&loss);
    rate.static_pad("src")
        .ok_or_else(|| EngineError::Internal("ALSA rate adapter has no src pad".into()))?
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(event) = info.event() {
                    compensate.lock().comp.event(event);
                } else if let Some(buffer) = info.buffer_mut() {
                    compensate.lock().compensate(buffer.make_mut());
                }
                gst::PadProbeReturn::Ok
            },
        );
    Ok(loss)
}
