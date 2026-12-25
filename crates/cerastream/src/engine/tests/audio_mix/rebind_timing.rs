//! Compare delayed input arrival with the track that actually left the mixer.
use std::collections::VecDeque;

use super::*;

/// The card the delayed rebind brings in.
const CAMERA: &str = "C";

struct Arrival {
    stage: &'static str,
    running_ns: u64,
    pts_ns: Option<u64>,
    duration_ns: Option<u64>,
}

#[derive(Clone)]
pub(super) struct Timeline {
    clock: gst::Clock,
    base: gst::ClockTime,
    rows: Arc<Mutex<VecDeque<Arrival>>>,
    /// The thread that opened the camera last, until its program end joins.
    camera_open: Arc<Mutex<Option<thread::ThreadId>>>,
    /// The capture and receiver this trace follows, by name, once probed.
    hooked: Arc<Mutex<Vec<String>>>,
}

impl Timeline {
    fn now(&self) -> u64 {
        self.clock.time().saturating_sub(self.base).nseconds()
    }

    fn record(&self, stage: &'static str, pts_ns: Option<u64>, duration_ns: Option<u64>) {
        let running_ns = self.now();
        let mut rows = self.rows.lock();
        if rows.len() == rows.capacity() {
            rows.pop_front();
        }
        rows.push_back(Arrival {
            stage,
            running_ns,
            pts_ns,
            duration_ns,
        });
    }

    pub(super) fn read(&self, chunk: &Chunk) {
        self.record(
            "window",
            Some(chunk.pts * 1_000_000),
            u64::try_from(chunk.samples.len())
                .ok()
                .map(|n| n * 1_000_000 / 48),
        );
    }

    /// Follows only the camera's own capture. A capture's program end joins the
    /// program on the thread that opened its source, right after that open.
    pub(super) fn opened(&self, card: &str, source: &gst::Element) {
        let here = thread::current().id();
        let mut camera_open = self.camera_open.lock();
        if card == CAMERA {
            *camera_open = Some(here);
            drop(camera_open);
            if self.watch(source, "src", "capture") {
                self.hooked.lock().push(source.name().to_string());
            }
        } else if *camera_open == Some(here) {
            *camera_open = None;
        }
    }

    /// Whether a probe now records `stage` at `element`'s `pad`.
    pub(super) fn watch(&self, element: &gst::Element, pad: &str, stage: &'static str) -> bool {
        let Some(pad) = element.static_pad(pad) else {
            return false;
        };
        let trace = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                trace.record(
                    stage,
                    buffer.pts().map(gst::ClockTime::nseconds),
                    buffer.duration().map(gst::ClockTime::nseconds),
                );
            }
            gst::PadProbeReturn::Ok
        })
        .is_some()
    }
}

pub(in crate::engine) struct Report {
    trace: Timeline,
    request_ns: u64,
    reply_ns: Option<u64>,
    window_ms: Option<u64>,
    samples: Vec<f64>,
}

impl Harness {
    pub(in crate::engine) fn trace_delayed_rebind(&self) -> Report {
        let trace = self.timing.get_or_init(|| Timeline {
            clock: self.pipeline.clock().unwrap(),
            base: self.pipeline.base_time().unwrap(),
            rows: Arc::new(Mutex::new(VecDeque::with_capacity(4096))),
            camera_open: Arc::default(),
            hooked: Arc::default(),
        });
        for (name, pad, stage) in [
            ("a_in_vol_1", "sink", "volume"),
            ("a_in_queue_1_1", "src", "mixer-input"),
            ("a_mix_caps_1", "src", "track"),
        ] {
            if let Some(element) = self.pipeline.by_name(name) {
                trace.watch(&element, pad, stage);
            }
        }
        let bridge = trace.clone();
        self.pipeline.connect_element_added(move |_, element| {
            let Some(receiver) = element.downcast_ref::<gst::Bin>().and_then(|capture| {
                capture
                    .children()
                    .into_iter()
                    .find(|child| child.name().starts_with("cerastream-program-audio-"))
            }) else {
                return;
            };
            // Another capture can join first, so its serial does not name the camera.
            let here = thread::current().id();
            // The receiver's existing age filter runs before this observer.
            if bridge
                .camera_open
                .lock()
                .take_if(|opener| *opener == here)
                .is_some()
                && bridge.watch(&receiver, "src", "bridge-accepted")
            {
                bridge.hooked.lock().push(receiver.name().to_string());
                // That filter drops what is over 20 ms late.
                let late = gst::ClockTime::from_mseconds(15);
                let clock = bridge.clock.downcast_ref::<FixtureClock>().unwrap();
                clock.follow(&receiver.static_pad("src").unwrap(), late);
            }
        });
        Report {
            trace: trace.clone(),
            request_ns: trace.now(),
            reply_ns: None,
            window_ms: None,
            samples: Vec::new(),
        }
    }
}

impl Report {
    /// The camera capture and program receiver this trace probes, by name.
    pub(in crate::engine) fn hooked(&self) -> Vec<String> {
        self.trace.hooked.lock().clone()
    }

    pub(in crate::engine) fn replied(&mut self) {
        self.reply_ns = Some(self.trace.now());
    }

    pub(in crate::engine) fn window(&mut self, h: &Harness, start: u64, end: u64) -> &[f64] {
        self.window_ms = Some(start);
        self.samples = h.window(1, start, end);
        &self.samples
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let rows = std::mem::take(&mut *self.trace.rows.lock());
        eprintln!(
            "delayed rebind request_ns={} reply_ns={:?} window_ms={:?} delay_ms=1500",
            self.request_ns, self.reply_ns, self.window_ms
        );
        if !self.samples.is_empty() {
            eprintln!(
                "camera dB {:?}, mic dB {:?}",
                slices(&self.samples, 600.0),
                slices(&self.samples, 1000.0)
            );
        }
        eprintln!("stage running_ns pts_ns duration_ns age_ns");
        for row in rows {
            let age = row.pts_ns.map(|pts| row.running_ns.saturating_sub(pts));
            eprintln!(
                "{} {} {:?} {:?} {:?}",
                row.stage, row.running_ns, row.pts_ns, row.duration_ns, age
            );
        }
    }
}
