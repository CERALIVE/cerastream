//! The live `fallbackswitch` graph — N caps-normalized source legs into one
//! switch, a typed `active-pad` actuator, and a pad-probe `switch_gap_ms` meter.
//!
//! Every leg terminates in an identical `videoconvert ! videoscale ! videorate !
//! capsfilter(<output caps>)` chain, so all legs present the *same* caps to
//! `fallbackswitch`. A switch therefore changes only which already-flowing buffer
//! is forwarded next — the encoder downstream never renegotiates and the gap is
//! bounded by one frame period (proven by the Task 2 fallbackswitch PoC).
//!
//! The switch is driven in **manual** mode (`auto-switch=false`): the engine
//! writes `active-pad`. This is deliberate — it is what lets the sticky
//! no-auto-switch-back policy hold, which `fallbackswitch`'s own priority
//! auto-switch would violate by snapping back to the highest-priority healthy pad.
//!
//! Root-free failover testing: each leg carries a drop gate
//! ([`start_dropping`](SwitchGraph::start_dropping)) that starves its feed, which
//! drives the leg's `fallbackswitch` `is-healthy` to `false` after `timeout` —
//! the same signal a yanked capture device produces, without needing
//! `v4l2loopback`/root.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::state::SwitchError;
use crate::graph::properties::CheckedPropertyExt;
use crate::graph::GraphError;

/// Default normalized output caps every leg is reconciled to.
pub const DEFAULT_OUTPUT_CAPS: &str = "video/x-raw,format=I420,width=640,height=480,framerate=30/1";

/// One measured manual switch: the inter-buffer gap at the `fallbackswitch` src
/// pad between the last pre-switch buffer and the first buffer after `active-pad`
/// was rewritten, in running time (wall clock only for untimestamped buffers).
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchSample {
    /// Zero-based switch index.
    pub index: usize,
    /// The leg id switched to.
    pub target: String,
    /// The measured gap in milliseconds.
    pub gap_ms: f64,
}

struct Pending {
    index: usize,
    target: String,
    pre: Instant,
    pre_running_time: Option<gst::ClockTime>,
}

#[derive(Default)]
struct MetricsInner {
    last_buffer: Option<Instant>,
    last_running_time: Option<gst::ClockTime>,
    pending: Option<Pending>,
    samples: Vec<SwitchSample>,
    buffers: u64,
}

struct Leg {
    id: String,
    sink_pad: gst::Pad,
    sink_pad_name: String,
    dropping: Arc<AtomicBool>,
    last_buffer: Arc<Mutex<Option<Instant>>>,
}

/// A live switching graph: source legs → `fallbackswitch` → encoder → fakesink.
pub struct SwitchGraph {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    legs: Vec<Leg>,
    metrics: Arc<Mutex<MetricsInner>>,
}

/// Builder for a [`SwitchGraph`].
pub struct SwitchGraphBuilder {
    output_caps: String,
    timeout_ns: u64,
    with_encoder: bool,
    legs: Vec<(String, gst::Element)>,
}

impl SwitchGraph {
    /// Start a builder normalizing every leg to `output_caps`.
    #[must_use]
    pub fn builder(output_caps: &str) -> SwitchGraphBuilder {
        SwitchGraphBuilder {
            output_caps: output_caps.to_string(),
            timeout_ns: super::policy::DEFAULT_FAILOVER_TIMEOUT_MS.saturating_mul(1_000_000),
            with_encoder: true,
            legs: Vec::new(),
        }
    }

    /// The underlying pipeline (state control, bus access in tests/examples).
    #[must_use]
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }

    /// Bring the pipeline to PLAYING and block until it gets there (or `timeout`).
    ///
    /// # Errors
    /// [`GraphError::Unsupported`] if the state change fails or times out.
    pub fn play(&self, timeout: Duration) -> Result<(), GraphError> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| GraphError::Unsupported(format!("set PLAYING failed: {e}")))?;
        let (res, _cur, _pending) = self.pipeline.state(gst::ClockTime::from_mseconds(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        ));
        res.map_err(|e| GraphError::Unsupported(format!("pipeline did not reach PLAYING: {e}")))?;
        Ok(())
    }

    /// Tear the pipeline down to NULL.
    pub fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Switch the active source to `id` (writes `fallbackswitch` `active-pad`) and
    /// arm the switch-gap meter for the next buffer.
    ///
    /// # Errors
    /// [`SwitchError::UnknownSource`] if `id` is not a leg.
    pub fn set_active(&self, id: &str) -> Result<(), SwitchError> {
        let leg = self
            .legs
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| SwitchError::UnknownSource(id.to_string()))?;
        {
            let mut m = self.metrics.lock();
            let pre = m.last_buffer.unwrap_or_else(Instant::now);
            let index = m.samples.len();
            self.switch
                .set_property_checked("active-pad", &leg.sink_pad)
                .map_err(|error| SwitchError::Property(error.to_string()))?;
            m.pending = Some(Pending {
                index,
                target: id.to_string(),
                pre,
                pre_running_time: m.last_running_time,
            });
        }
        Ok(())
    }

    /// The id of the currently active leg, resolved from `active-pad`.
    #[must_use]
    pub fn active_id(&self) -> Option<String> {
        let active = self.switch.property::<Option<gst::Pad>>("active-pad")?;
        let name = active.name();
        self.legs
            .iter()
            .find(|l| l.sink_pad_name == name)
            .map(|l| l.id.clone())
    }

    /// `fallbackswitch`'s own health verdict for leg `id` (its sink-pad
    /// `is-healthy` property) — the authoritative failover signal.
    #[must_use]
    pub fn leg_is_healthy(&self, id: &str) -> Option<bool> {
        let leg = self.legs.iter().find(|l| l.id == id)?;
        Some(leg.sink_pad.property::<bool>("is-healthy"))
    }

    /// How long (ms) since a buffer last reached leg `id`'s switch input. An
    /// independent starvation cross-check of [`leg_is_healthy`](Self::leg_is_healthy).
    #[must_use]
    pub fn leg_idle_ms(&self, id: &str) -> Option<f64> {
        let leg = self.legs.iter().find(|l| l.id == id)?;
        let last = *leg.last_buffer.lock();
        Some(last.map_or(f64::INFINITY, |t| {
            Instant::now().saturating_duration_since(t).as_secs_f64() * 1000.0
        }))
    }

    /// Starve leg `id` (simulates that source's device dying).
    pub fn start_dropping(&self, id: &str) {
        if let Some(leg) = self.legs.iter().find(|l| l.id == id) {
            leg.dropping.store(true, Ordering::Relaxed);
        }
    }

    /// Resume leg `id` (simulates the device returning).
    pub fn stop_dropping(&self, id: &str) {
        if let Some(leg) = self.legs.iter().find(|l| l.id == id) {
            leg.dropping.store(false, Ordering::Relaxed);
        }
    }

    /// Total buffers forwarded by the switch (output liveness counter).
    #[must_use]
    pub fn buffers(&self) -> u64 {
        self.metrics.lock().buffers
    }

    /// All recorded switch-gap samples.
    #[must_use]
    pub fn samples(&self) -> Vec<SwitchSample> {
        self.metrics.lock().samples.clone()
    }

    /// Whether the most recent [`set_active`](Self::set_active) has been measured
    /// yet (the post-switch buffer arrived).
    #[must_use]
    pub fn switch_settled(&self) -> bool {
        self.metrics.lock().pending.is_none()
    }

    /// Drain and stringify any error messages currently on the pipeline bus.
    #[must_use]
    pub fn drain_bus_errors(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Some(bus) = self.pipeline.bus() else {
            return out;
        };
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                let src = msg
                    .src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_default();
                out.push(format!("{src}: {}", err.error()));
            }
        }
        out
    }
}

impl SwitchGraphBuilder {
    /// Set the `fallbackswitch` timeout (the missed-frame budget before a leg is
    /// declared unhealthy). Milliseconds.
    #[must_use]
    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ns = ms.saturating_mul(1_000_000);
        self
    }

    /// Include a real `x264enc` terminal (proves the encoder never renegotiates on
    /// a switch). Disable for a lighter raw-only graph.
    #[must_use]
    pub fn encoder(mut self, on: bool) -> Self {
        self.with_encoder = on;
        self
    }

    /// Add a leg whose `head` element exposes a static `src` pad of raw video.
    #[must_use]
    pub fn add_leg(mut self, id: &str, head: gst::Element) -> Self {
        self.legs.push((id.to_string(), head));
        self
    }

    /// Add a `videotestsrc` leg (the test/soak source). `pattern` is a
    /// `videotestsrc` pattern name (e.g. `ball`, `smpte`, `snow`).
    ///
    /// # Errors
    /// [`GraphError::MissingElement`]/[`GraphError::ElementBuild`] if
    /// `videotestsrc` cannot be built.
    pub fn add_test_pattern(self, id: &str, pattern: &str) -> Result<Self, GraphError> {
        let src = make("videotestsrc")?;
        src.set_property_checked("is-live", true)?;
        src.set_property_from_str_checked("pattern", pattern)?;
        Ok(self.add_leg(id, src))
    }

    /// Realize the graph.
    ///
    /// # Errors
    /// [`GraphError`] on a missing element, build, caps, or link failure, or if no
    /// legs were added.
    pub fn build(self) -> Result<SwitchGraph, GraphError> {
        if self.legs.is_empty() {
            return Err(GraphError::Unsupported(
                "switch graph needs at least one leg".into(),
            ));
        }

        let pipeline = gst::Pipeline::new();
        let switch = make("fallbackswitch")?;
        switch.set_property_checked("auto-switch", false)?;
        switch.set_property_checked("timeout", self.timeout_ns)?;
        pipeline
            .add(&switch)
            .map_err(|e| GraphError::Unsupported(format!("add fallbackswitch: {e}")))?;

        let metrics = Arc::new(Mutex::new(MetricsInner::default()));
        let mut legs = Vec::with_capacity(self.legs.len());

        for (index, (id, head)) in self.legs.into_iter().enumerate() {
            let leg = build_leg(&pipeline, &switch, &self.output_caps, index, id, head)?;
            legs.push(leg);
        }

        build_terminal(&pipeline, &switch, self.with_encoder, &metrics)?;

        // Default the program to the first (highest-priority) leg.
        switch.set_property_checked("active-pad", &legs[0].sink_pad)?;

        Ok(SwitchGraph {
            pipeline,
            switch,
            legs,
            metrics,
        })
    }
}

pub(super) fn make(factory: &str) -> Result<gst::Element, GraphError> {
    if gst::ElementFactory::find(factory).is_none() {
        return Err(GraphError::MissingElement(factory.to_string()));
    }
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|source| GraphError::ElementBuild {
            factory: factory.to_string(),
            source,
        })
}

pub(super) fn link(from: &gst::Element, to: &gst::Element) -> Result<(), GraphError> {
    from.link(to).map_err(|source| GraphError::Link {
        from: from.name().to_string(),
        to: to.name().to_string(),
        source,
    })
}

/// Run a pad-probe body on the streaming thread, containing any panic so it can
/// never unwind across the GStreamer FFI boundary (which is UB/abort). A caught
/// panic drops that buffer's bookkeeping and forwards the buffer (`Ok`).
pub(super) fn guard_probe(body: impl FnOnce() -> gst::PadProbeReturn) -> gst::PadProbeReturn {
    std::panic::catch_unwind(AssertUnwindSafe(body)).unwrap_or(gst::PadProbeReturn::Ok)
}

/// Test-only fault injector: when armed, the next streaming-thread probe tick
/// panics *while holding its lock*, exercising the [`guard_probe`] containment
/// path and proving a `parking_lot` lock is never left poisoned.
#[cfg(test)]
pub(super) static PROBE_PANIC: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
fn fault_injection_point() {
    if PROBE_PANIC.load(Ordering::Relaxed) {
        panic!("injected pad-probe panic (test hook)");
    }
}

#[cfg(not(test))]
#[inline(always)]
fn fault_injection_point() {}

/// The terminal `switch_gap_ms` meter probe body (one per forwarded buffer).
fn switch_meter_tick(
    metrics: &Mutex<MetricsInner>,
    running_time: Option<gst::ClockTime>,
) -> gst::PadProbeReturn {
    guard_probe(|| {
        let now = Instant::now();
        let mut m = metrics.lock();
        fault_injection_point();
        if let Some(p) = m.pending.take() {
            // Stream time, not delivery time: a frame the streaming thread forwards
            // late is still contiguous; only a missing frame widens this gap.
            let gap_ms = match (p.pre_running_time, running_time) {
                (Some(pre), Some(post)) => post.saturating_sub(pre).nseconds() as f64 / 1e6,
                _ => now.saturating_duration_since(p.pre).as_secs_f64() * 1000.0,
            };
            m.samples.push(SwitchSample {
                index: p.index,
                target: p.target,
                gap_ms,
            });
        }
        m.last_buffer = Some(now);
        m.last_running_time = running_time;
        m.buffers += 1;
        gst::PadProbeReturn::Ok
    })
}

/// The running time of the buffer in `info`, from `pad`'s sticky time segment.
fn buffer_running_time(pad: &gst::Pad, info: &gst::PadProbeInfo) -> Option<gst::ClockTime> {
    let pts = info.buffer()?.pts()?;
    let segment = pad.sticky_event::<gst::event::Segment>(0)?;
    segment
        .segment()
        .downcast_ref::<gst::ClockTime>()?
        .to_running_time(pts)
}

/// The per-leg idle-clock probe body (stamps the leg's last-buffer instant).
fn leg_clock_tick(clock: &Mutex<Option<Instant>>) -> gst::PadProbeReturn {
    guard_probe(|| {
        let mut c = clock.lock();
        fault_injection_point();
        *c = Some(Instant::now());
        gst::PadProbeReturn::Ok
    })
}

fn build_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    output_caps: &str,
    index: usize,
    id: String,
    head: gst::Element,
) -> Result<Leg, GraphError> {
    let convert = make("videoconvert")?;
    let scale = make("videoscale")?;
    scale.set_property_checked("add-borders", true)?;
    let rate = make("videorate")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str_checked(output_caps)?;
    capsfilter.set_property_checked("caps", &caps)?;
    let queue = make("queue")?;

    let chain = [&head, &convert, &scale, &rate, &capsfilter, &queue];
    for e in chain {
        pipeline
            .add(e)
            .map_err(|err| GraphError::Unsupported(format!("add leg element: {err}")))?;
    }
    link(&head, &convert)?;
    link(&convert, &scale)?;
    link(&scale, &rate)?;
    link(&rate, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| GraphError::Unsupported("fallbackswitch denied a sink pad".into()))?;
    sink_pad.set_property_checked("priority", u32::try_from(index).unwrap_or(u32::MAX))?;
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| GraphError::Unsupported("queue has no src pad".into()))?;
    queue_src.link(&sink_pad).map_err(|e| {
        GraphError::Unsupported(format!("link {} -> {}: {e}", queue.name(), sink_pad.name()))
    })?;

    let dropping = Arc::new(AtomicBool::new(false));
    let head_src = head
        .static_pad("src")
        .ok_or_else(|| GraphError::Unsupported("leg head has no src pad".into()))?;
    let drop_flag = Arc::clone(&dropping);
    head_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        guard_probe(|| {
            if drop_flag.load(Ordering::Relaxed) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        })
    });

    let last_buffer = Arc::new(Mutex::new(None));
    let clock = Arc::clone(&last_buffer);
    sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        leg_clock_tick(&clock)
    });

    let sink_pad_name = sink_pad.name().to_string();
    Ok(Leg {
        id,
        sink_pad,
        sink_pad_name,
        dropping,
        last_buffer,
    })
}

fn build_terminal(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    with_encoder: bool,
    metrics: &Arc<Mutex<MetricsInner>>,
) -> Result<(), GraphError> {
    let switch_src = switch
        .static_pad("src")
        .ok_or_else(|| GraphError::Unsupported("fallbackswitch has no src pad".into()))?;
    let meter = Arc::clone(metrics);
    switch_src.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        switch_meter_tick(&meter, buffer_running_time(pad, info))
    });

    let queue = make("queue")?;
    pipeline
        .add(&queue)
        .map_err(|e| GraphError::Unsupported(format!("add terminal queue: {e}")))?;
    link(switch, &queue)?;

    let mut tail = queue;
    if with_encoder {
        let enc = make("x264enc")?;
        enc.set_property_from_str_checked("speed-preset", "superfast")?;
        enc.set_property_from_str_checked("tune", "zerolatency")?;
        enc.set_property_checked("key-int-max", 30u32)?;
        let parse = make("h264parse")?;
        for e in [&enc, &parse] {
            pipeline
                .add(e)
                .map_err(|err| GraphError::Unsupported(format!("add encoder: {err}")))?;
        }
        link(&tail, &enc)?;
        link(&enc, &parse)?;
        tail = parse;
    }

    let sink = make("fakesink")?;
    sink.set_property_checked("sync", false)?;
    sink.set_property_checked("async", false)?;
    pipeline
        .add(&sink)
        .map_err(|e| GraphError::Unsupported(format!("add fakesink: {e}")))?;
    link(&tail, &sink)?;
    Ok(())
}

pub(super) trait CapsFromStr: Sized {
    fn from_str_checked(s: &str) -> Result<Self, GraphError>;
}

impl CapsFromStr for gst::Caps {
    fn from_str_checked(s: &str) -> Result<Self, GraphError> {
        use std::str::FromStr;
        gst::Caps::from_str(s).map_err(|source| GraphError::Caps {
            caps: s.to_string(),
            source,
        })
    }
}

#[cfg(test)]
impl SwitchGraphBuilder {
    pub(super) fn timeout_ns_for_test(&self) -> u64 {
        self.timeout_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_ok(r: gst::PadProbeReturn) -> bool {
        matches!(r, gst::PadProbeReturn::Ok)
    }

    /// `PROBE_PANIC` is process-global: tests that tick probes must not overlap.
    static PROBE_TESTS: Mutex<()> = Mutex::new(());

    /// A panic raised on the streaming thread inside a pad probe — even *while a
    /// metrics/leg-clock guard is held* — is contained: the probe returns `Ok`,
    /// the process does not abort, the `parking_lot` lock is neither poisoned nor
    /// left locked, and the next buffer's probe plus the `switch_gap_ms` /
    /// `leg_idle_ms` control-side readers keep working.
    #[test]
    fn pad_probe_panic_is_contained_and_locks_survive() {
        let _serial = PROBE_TESTS.lock();
        let metrics = Arc::new(Mutex::new(MetricsInner::default()));
        let clock: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        // Arm a switch so the meter tick has a real pending sample to either drop
        // (on the panicking tick) or measure (on the recovered tick).
        metrics.lock().pending = Some(Pending {
            index: 0,
            target: "b".into(),
            pre: Instant::now(),
            pre_running_time: None,
        });

        PROBE_PANIC.store(true, Ordering::Relaxed);
        assert!(
            is_ok(switch_meter_tick(&metrics, None)),
            "meter panic must be contained"
        );
        assert!(
            is_ok(leg_clock_tick(&clock)),
            "leg-clock panic must be contained"
        );

        // The lock is released (not poisoned, not held): re-acquiring it here would
        // hang or fail if the guard had leaked across the unwind.
        {
            let m = metrics.lock();
            assert_eq!(m.buffers, 0, "panicking tick must not count a buffer");
            assert!(
                m.pending.is_some(),
                "pending switch survives the dropped tick"
            );
        }
        assert!(
            clock.lock().is_none(),
            "panicking leg-clock tick must not stamp"
        );

        PROBE_PANIC.store(false, Ordering::Relaxed);
        assert!(
            is_ok(switch_meter_tick(&metrics, None)),
            "subsequent meter tick works"
        );
        assert!(
            is_ok(leg_clock_tick(&clock)),
            "subsequent leg-clock tick works"
        );

        let m = metrics.lock();
        assert_eq!(m.buffers, 1, "subsequent buffer is counted");
        assert_eq!(m.samples.len(), 1, "switch_gap_ms measured after recovery");
        assert_eq!(m.samples[0].target, "b");
        drop(m);
        assert!(
            clock.lock().is_some(),
            "leg_idle_ms clock stamped after recovery"
        );
    }

    fn arm_switch(metrics: &Mutex<MetricsInner>, pre_running_time: Option<gst::ClockTime>) {
        metrics.lock().pending = Some(Pending {
            index: 0,
            target: "b".into(),
            pre: Instant::now()
                .checked_sub(Duration::from_millis(80))
                .expect("monotonic clock is past 80 ms"),
            pre_running_time,
        });
    }

    /// A post-switch frame that is one frame interval later in the stream is a
    /// one-frame gap, however late the streaming thread delivered it.
    #[test]
    fn switch_gap_is_the_stream_time_between_frames_not_delivery_delay() {
        let _serial = PROBE_TESTS.lock();
        let metrics = Mutex::new(MetricsInner::default());
        let pre = gst::ClockTime::from_seconds(1);
        arm_switch(&metrics, Some(pre));

        assert!(is_ok(switch_meter_tick(
            &metrics,
            Some(pre + gst::ClockTime::from_nseconds(33_333_333))
        )));

        let gap = metrics.lock().samples[0].gap_ms;
        assert!((gap - 33.333).abs() < 0.001, "gap {gap} ms");
    }

    #[test]
    fn untimestamped_buffers_keep_the_wall_clock_gap() {
        let _serial = PROBE_TESTS.lock();
        let metrics = Mutex::new(MetricsInner::default());
        arm_switch(&metrics, None);

        assert!(is_ok(switch_meter_tick(&metrics, None)));

        let gap = metrics.lock().samples[0].gap_ms;
        assert!(gap >= 80.0, "gap {gap} ms");
    }

    #[test]
    fn timeout_ms_saturates_instead_of_overflowing() {
        let builder = SwitchGraph::builder(DEFAULT_OUTPUT_CAPS).timeout_ms(u64::MAX);
        assert_eq!(builder.timeout_ns_for_test(), u64::MAX);
    }
}
