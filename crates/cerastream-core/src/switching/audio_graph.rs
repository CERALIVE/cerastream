//! The live audio `fallbackswitch` graph — the audio mirror of [`super::graph`].
//!
//! N caps-normalized audio legs into one switch, a typed `active-pad` actuator,
//! and a pad-probe `switch_gap_ms` meter. Every leg terminates in an identical
//! `audioconvert ! audioresample ! capsfilter(<output caps>)` chain, so all legs
//! present the *same* caps to the switch. A switch therefore changes only which
//! already-flowing buffer is forwarded next — the audio encoder downstream never
//! renegotiates (proven by [`AudioSwitchGraph::encoder_caps_seen`], the audio
//! analogue of the video graph's encoder-stability claim).
//!
//! Like the video switch it runs in **manual** mode (`auto-switch=false`): the
//! engine writes `active-pad`, which is what lets the sticky no-auto-switch-back
//! policy hold (`fallbackswitch`'s own priority auto-switch would snap back to the
//! highest-priority healthy pad).
//!
//! **Gated behind ≥2 audio sources.** A single-source program keeps the existing
//! linear audio chain emitted by [`crate::graph::build`] (byte-identical to the
//! golden corpus); the switcher is built only when ≥2 audio sources are
//! configured, so [`AudioSwitchGraphBuilder::build`] rejects a lone leg.
//!
//! Root-free failover testing mirrors the video graph: each leg carries a drop
//! gate ([`start_dropping`](AudioSwitchGraph::start_dropping)) that starves its
//! feed, driving the leg's `fallbackswitch` `is-healthy` to `false` after
//! `timeout` — the same signal a yanked audio device produces.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::graph::{guard_probe, link, make, CapsFromStr, SwitchSample};
use super::state::SwitchError;
use crate::graph::properties::CheckedPropertyExt;
use crate::graph::GraphError;

/// Default normalized audio caps every leg is reconciled to: interleaved S16LE
/// stereo at the corpus 48 kHz rate. Fully fixed (format, rate, channels,
/// layout) so the encoder negotiates exactly one caps for the program's life.
pub const DEFAULT_AUDIO_CAPS: &str =
    "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";

/// Minimum audio legs before a switcher is built — the ≥2-source gate. With one
/// source there is nothing to switch between, so the program keeps the linear
/// audio chain (byte-identical to the golden fixtures).
const MIN_AUDIO_LEGS: usize = 2;

struct Pending {
    index: usize,
    target: String,
    pre: Instant,
}

#[derive(Default)]
struct MetricsInner {
    last_buffer: Option<Instant>,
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

/// A live audio switching graph: source legs → `fallbackswitch` → audio encoder
/// → fakesink.
pub struct AudioSwitchGraph {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    legs: Vec<Leg>,
    metrics: Arc<Mutex<MetricsInner>>,
    encoder_caps: Arc<Mutex<Vec<String>>>,
}

/// Builder for an [`AudioSwitchGraph`].
pub struct AudioSwitchGraphBuilder {
    output_caps: String,
    timeout_ns: u64,
    with_encoder: bool,
    legs: Vec<(String, gst::Element)>,
}

impl AudioSwitchGraph {
    /// Start a builder normalizing every leg to `output_caps`.
    #[must_use]
    pub fn builder(output_caps: &str) -> AudioSwitchGraphBuilder {
        AudioSwitchGraphBuilder {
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

    /// Starve leg `id` (simulates that source's audio device dying).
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

    /// The distinct caps the audio encoder's sink pad has negotiated. A
    /// caps-locked switch keeps this at exactly one entry across any number of
    /// switches — the load-bearing "encoder never renegotiates" invariant.
    #[must_use]
    pub fn encoder_caps_seen(&self) -> Vec<String> {
        self.encoder_caps.lock().clone()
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

impl AudioSwitchGraphBuilder {
    /// Set the `fallbackswitch` timeout (the missed-buffer budget before a leg is
    /// declared unhealthy). Milliseconds.
    #[must_use]
    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ns = ms.saturating_mul(1_000_000);
        self
    }

    /// Include a real `opusenc` terminal (proves the encoder never renegotiates
    /// on a switch). Disable for a lighter raw-only graph.
    #[must_use]
    pub fn encoder(mut self, on: bool) -> Self {
        self.with_encoder = on;
        self
    }

    /// Add a leg whose `head` element exposes a static `src` pad of raw audio.
    #[must_use]
    pub fn add_leg(mut self, id: &str, head: gst::Element) -> Self {
        self.legs.push((id.to_string(), head));
        self
    }

    /// Add an `audiotestsrc` leg (the test/soak source). `wave` is an
    /// `audiotestsrc` wave name (e.g. `sine`, `ticks`, `pink-noise`).
    ///
    /// # Errors
    /// [`GraphError::MissingElement`]/[`GraphError::ElementBuild`] if
    /// `audiotestsrc` cannot be built.
    pub fn add_test_tone(self, id: &str, wave: &str) -> Result<Self, GraphError> {
        let src = make("audiotestsrc")?;
        src.set_property_checked("is-live", true)?;
        src.set_property_from_str_checked("wave", wave)?;
        Ok(self.add_leg(id, src))
    }

    /// Realize the graph.
    ///
    /// # Errors
    /// [`GraphError::Unsupported`] if fewer than two legs were added (the
    /// ≥2-source gate — a lone source keeps the linear audio chain), or any
    /// [`GraphError`] on a missing element, build, caps, or link failure.
    pub fn build(self) -> Result<AudioSwitchGraph, GraphError> {
        if self.legs.len() < MIN_AUDIO_LEGS {
            return Err(GraphError::Unsupported(format!(
                "audio switcher needs >={MIN_AUDIO_LEGS} sources (got {}); a single source keeps the linear audio chain",
                self.legs.len()
            )));
        }

        let pipeline = gst::Pipeline::new();
        let switch = make("fallbackswitch")?;
        switch.set_property_checked("auto-switch", false)?;
        switch.set_property_checked("timeout", self.timeout_ns)?;
        pipeline
            .add(&switch)
            .map_err(|e| GraphError::Unsupported(format!("add fallbackswitch: {e}")))?;

        let metrics = Arc::new(Mutex::new(MetricsInner::default()));
        let encoder_caps = Arc::new(Mutex::new(Vec::new()));
        let mut legs = Vec::with_capacity(self.legs.len());

        for (index, (id, head)) in self.legs.into_iter().enumerate() {
            let leg = build_audio_leg(&pipeline, &switch, &self.output_caps, index, id, head)?;
            legs.push(leg);
        }

        build_audio_terminal(
            &pipeline,
            &switch,
            self.with_encoder,
            &metrics,
            &encoder_caps,
        )?;

        // Default the program to the first (highest-priority) leg.
        switch.set_property_checked("active-pad", &legs[0].sink_pad)?;

        Ok(AudioSwitchGraph {
            pipeline,
            switch,
            legs,
            metrics,
            encoder_caps,
        })
    }
}

/// Test-only fault injector mirroring [`super::graph`]: when armed, the next
/// streaming-thread probe tick panics *while holding its lock*, exercising the
/// [`guard_probe`] containment path and proving a `parking_lot` lock is never
/// left poisoned.
#[cfg(test)]
pub(super) static PROBE_PANIC: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
fn fault_injection_point() {
    if PROBE_PANIC.load(Ordering::Relaxed) {
        panic!("injected audio pad-probe panic (test hook)");
    }
}

#[cfg(not(test))]
#[inline(always)]
fn fault_injection_point() {}

/// The terminal `switch_gap_ms` meter probe body (one per forwarded buffer).
fn switch_meter_tick(metrics: &Mutex<MetricsInner>) -> gst::PadProbeReturn {
    guard_probe(|| {
        let now = Instant::now();
        let mut m = metrics.lock();
        fault_injection_point();
        if let Some(p) = m.pending.take() {
            let gap_ms = now.saturating_duration_since(p.pre).as_secs_f64() * 1000.0;
            m.samples.push(SwitchSample {
                index: p.index,
                target: p.target,
                gap_ms,
            });
        }
        m.last_buffer = Some(now);
        m.buffers += 1;
        gst::PadProbeReturn::Ok
    })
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

fn build_audio_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    output_caps: &str,
    index: usize,
    id: String,
    head: gst::Element,
) -> Result<Leg, GraphError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str_checked(output_caps)?;
    capsfilter.set_property_checked("caps", &caps)?;
    let queue = make("queue")?;

    let chain = [&head, &convert, &resample, &capsfilter, &queue];
    for e in chain {
        pipeline
            .add(e)
            .map_err(|err| GraphError::Unsupported(format!("add audio leg element: {err}")))?;
    }
    link(&head, &convert)?;
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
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
        .ok_or_else(|| GraphError::Unsupported("audio leg head has no src pad".into()))?;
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

fn build_audio_terminal(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    with_encoder: bool,
    metrics: &Arc<Mutex<MetricsInner>>,
    encoder_caps: &Arc<Mutex<Vec<String>>>,
) -> Result<(), GraphError> {
    let switch_src = switch
        .static_pad("src")
        .ok_or_else(|| GraphError::Unsupported("fallbackswitch has no src pad".into()))?;
    let meter = Arc::clone(metrics);
    switch_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        switch_meter_tick(&meter)
    });

    let queue = make("queue")?;
    pipeline
        .add(&queue)
        .map_err(|e| GraphError::Unsupported(format!("add terminal queue: {e}")))?;
    link(switch, &queue)?;

    let mut tail = queue;
    if with_encoder {
        let enc = make("opusenc")?;
        pipeline
            .add(&enc)
            .map_err(|err| GraphError::Unsupported(format!("add audio encoder: {err}")))?;
        link(&tail, &enc)?;

        // Record every caps the encoder negotiates. Caps-locked legs let it see
        // exactly one; a renegotiation on switch would append a second.
        let enc_sink = enc
            .static_pad("sink")
            .ok_or_else(|| GraphError::Unsupported("audio encoder has no sink pad".into()))?;
        let caps_log = Arc::clone(encoder_caps);
        enc_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            guard_probe(|| {
                if let Some(gst::PadProbeData::Event(ref ev)) = info.data {
                    if let gst::EventView::Caps(c) = ev.view() {
                        let s = c.caps().to_string();
                        let mut log = caps_log.lock();
                        if !log.contains(&s) {
                            log.push(s);
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            })
        });
        tail = enc;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn is_ok(r: gst::PadProbeReturn) -> bool {
        matches!(r, gst::PadProbeReturn::Ok)
    }

    /// Audio mirror of the video graph's containment test: a panic raised inside
    /// an audio pad probe — even while a metrics/leg-clock guard is held — returns
    /// `Ok`, does not abort, leaves the `parking_lot` lock neither poisoned nor
    /// held, and the next probe plus the `switch_gap_ms` / `leg_idle_ms` readers
    /// keep working.
    #[test]
    fn pad_probe_panic_is_contained_and_locks_survive() {
        let metrics = Arc::new(Mutex::new(MetricsInner::default()));
        let clock: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        metrics.lock().pending = Some(Pending {
            index: 0,
            target: "b".into(),
            pre: Instant::now(),
        });

        PROBE_PANIC.store(true, Ordering::Relaxed);
        assert!(
            is_ok(switch_meter_tick(&metrics)),
            "meter panic must be contained"
        );
        assert!(
            is_ok(leg_clock_tick(&clock)),
            "leg-clock panic must be contained"
        );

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
            is_ok(switch_meter_tick(&metrics)),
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
}
