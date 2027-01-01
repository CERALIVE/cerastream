//! Program-leg builder, appsink egress callback, switch-gap metering, and the
//! bitrate/bus control loops, extracted from the engine facade (E5, no behavior
//! change).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;

use super::encode::property_error;
use cerastream_bitrate::{
    AdaptiveConfig, AimdConfig, BalancerKind, BalancerRunner, Config as BitrateConfig, LinkStats,
};
use cerastream_core::config::Config;
use cerastream_core::graph::properties::{apply_properties, CheckedPropertyExt};
use cerastream_core::graph::ElementSpec;
use cerastream_hal::platform::{Provider, Slot};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::BalancerAlgorithm;
use cerastream_ipc::EventBus;
use cerastream_transport::Transport;

use crate::spool::DiskSpool;

use super::bitrate_bounds::LiveBitrateBounds;
use super::capture_rebind::bus_error::CaptureErrorRouter;
use super::catchup::CatchUpRing;
use super::encode::{floor_bitrate_kbps, link, make_from_spec};
use super::meter_bridge::StreamingLevelTap;
use super::platform_plan::PlatformPlan;
use super::SwitchMetrics;

#[cfg(test)]
#[path = "tests/fallback_timing.rs"]
mod fallback_timing;

#[cfg(test)]
#[path = "tests/late_audio_latency.rs"]
mod late_audio_latency;

#[cfg(test)]
#[path = "tests/transport_bitrate.rs"]
mod transport_bitrate;

// Let the existing scaler enlarge the moving ball uniformly. Drawing every UHD
// pixel on the source thread leaves videorate repeating late pictures.
fn ball_render_filter(output: &str) -> Option<ElementSpec> {
    let mut caps = output.parse::<gst::Caps>().ok()?;
    let video = caps.structure(0)?;
    let w = video.get::<i32>("width").ok()?;
    let h = video.get::<i32>("height").ok()?;
    if !matches!((w, h), (3840, 2160) | (2160, 3840)) {
        return None;
    }
    caps.make_mut().set("width", w / 3);
    caps.make_mut().set("height", h / 3);
    Some(ElementSpec::caps(&caps.to_string()))
}

pub(crate) fn synthetic_leg_plan(
    caps: &str,
    pattern: &str,
    plan: PlatformPlan,
) -> Vec<ElementSpec> {
    let src = ElementSpec::new("videotestsrc")
        .prop("is-live", "true")
        .prop("pattern", pattern);
    let normalize = match plan.provider(Slot::Normalize) {
        Ok(Provider::Element(decl)) => decl,
        _ => unreachable!("every built-in Normalize slot declares an element"),
    };
    let convert = cerastream_core::graph::normalization::scaler(normalize.factory);
    let scale = normalize
        .needs_scaler
        .then(|| cerastream_core::graph::normalization::scaler("videoscale"));
    let mut chain = vec![src];
    if pattern == "ball" {
        chain.extend(ball_render_filter(caps));
    }
    chain.push(convert);
    chain.extend(scale);
    chain.extend([
        ElementSpec::new("videorate"),
        ElementSpec::caps(caps),
        ElementSpec::new("queue"),
    ]);
    chain
}

pub(crate) fn build_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: &gst::Caps,
    index: usize,
    pattern: &str,
    plan: PlatformPlan,
) -> Result<(gst::Pad, Vec<gst::Element>), EngineError> {
    let chain = synthetic_leg_plan(&caps.to_string(), pattern, plan)
        .iter()
        .map(|spec| {
            let element = make_from_spec(spec)?;
            apply_properties(&element, spec).map_err(property_error)?;
            Ok(element)
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    let rate = &chain[chain.len() - 3];
    if pattern != "black" {
        // It starts long after the program did: never fill in the time before its first frame.
        rate.set_property_checked("skip-to-first", true)
            .map_err(property_error)?;
    }
    let clock = pipeline.downgrade();
    rate.static_pad("sink")
        .ok_or_else(|| EngineError::Internal("videorate has no sink pad".to_string()))?
        .add_probe(gst::PadProbeType::BUFFER, move |pad, probe| {
            let timestamp = clock.upgrade().and_then(|pipeline| {
                let now = pipeline.current_running_time()?;
                let event = pad.sticky_event::<gst::event::Segment>(0)?;
                event
                    .segment()
                    .downcast_ref::<gst::ClockTime>()?
                    .position_from_running_time(now)
            });
            if let (Some(timestamp), Some(buffer)) = (timestamp, probe.buffer_mut()) {
                // Synthetic frame-count PTS falls behind after backpressure or slow
                // rendering. Stamp ready time before videorate restores cadence;
                // changing the buffer header retains the converter's pixel memory.
                let buffer = buffer.make_mut();
                buffer.set_pts(timestamp);
                buffer.set_dts(gst::ClockTime::NONE);
            }
            gst::PadProbeReturn::Ok
        });
    for e in &chain {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add leg element: {err}")))?;
    }
    for pair in chain.windows(2) {
        link(&pair[0], &pair[1])?;
    }

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("fallbackswitch denied a sink pad".to_string()))?;
    sink_pad
        .set_property_checked("priority", u32::try_from(index).unwrap_or(u32::MAX))
        .map_err(property_error)?;
    let queue_src = chain[chain.len() - 1]
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("queue has no src pad".to_string()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link leg into switch: {e}")))?;
    Ok((sink_pad, chain))
}

thread_local! {
    /// The switch input this thread last brought a frame to. The switch pushes a frame out
    /// on the thread that brought it in, so at its output this is where the frame is from.
    static SWITCH_INPUT: RefCell<Option<gst::glib::GString>> = const { RefCell::new(None) };
}

/// Meter the ≤2-frame switch gap: a buffer probe on the realized switcher's src
/// pad records the inter-buffer gap across a pending manual switch (the same
/// probe the hand-built terminal installed).
///
/// At the cut, a frame of the replaced input can still be on its way out. Only one that
/// came in on the new input ends the gap.
pub(crate) fn attach_switch_metrics(
    switch: &gst::Element,
    metrics: &Arc<Mutex<SwitchMetrics>>,
) -> Result<(), EngineError> {
    let switch_src = switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("fallbackswitch has no src pad".to_string()))?;
    let follow = |input: &gst::Pad| {
        let name = input.name();
        input.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            SWITCH_INPUT.set(Some(name.clone()));
            gst::PadProbeReturn::Ok
        });
    };
    switch.sink_pads().iter().for_each(follow);
    // A camera that rejoins comes back on a new pad.
    switch.connect_pad_added(move |_, pad| {
        if pad.direction() == gst::PadDirection::Sink {
            follow(pad);
        }
    });
    let meter = Arc::clone(metrics);
    switch_src.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let now = Instant::now();
        let position = super::build::buffer_time(pad, info);
        let mut m = meter.lock();
        let ended = m.pending.take_if(|(input, _)| {
            SWITCH_INPUT.with_borrow(|from| from.as_deref() == Some(input.as_str()))
        });
        if let Some((_, pre)) = ended {
            m.last_gap_ms = Some(now.duration_since(pre).as_secs_f64() * 1000.0);
        }
        m.last_buffer = Some(now);
        m.position = position.or(m.position);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

/// Wire the program appsink to the session's catch-up ring.
///
/// ADR-0009 §5: the callback does ONE thing — a non-blocking bounded push onto
/// the ring — and always reports `Ok`. It never calls `transport.send`, never
/// observes a transport error, and never decides watchdog eligibility, so a transport fault
/// can no longer pause the streaming task, kill the pipeline, or trigger the 3 s
/// `audio_actuator_loop` rebuild storm that came with it. Survivability is now
/// unconditional rather than a property of whether a disk spool happened to
/// exist.
///
/// `produced` is the session's PRODUCTION counter, and this boundary is the only
/// place it can honestly be taken: everything downstream of here has already been
/// filtered by whether the link happened to be up. It is deliberately NOT
/// [`cerastream_core::liveness::FrameLiveness`], the ADR-0009 egress signal.
/// The ring also timestamps the producer push for watchdog supervision.
pub(crate) fn attach_appsink(
    sink: &gst::Element,
    ring: Arc<CatchUpRing>,
    produced: Arc<AtomicU64>,
    origin: Instant,
) -> Result<(), EngineError> {
    let appsink = sink
        .clone()
        .dynamic_cast::<gst_app::AppSink>()
        .map_err(|_| EngineError::Internal("program sink is not an AppSink".to_string()))?;
    appsink
        .set_property_checked("emit-signals", false)
        .map_err(property_error)?;
    appsink
        .set_property_checked("sync", false)
        .map_err(property_error)?;
    let program = appsink
        .parent()
        .and_then(|p| p.downcast::<gst::Pipeline>().ok())
        .and_then(|p| super::launch_watch::watch(&p));

    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let observer = program
                    .as_ref()
                    .filter(|g| g.observing.load(Ordering::Acquire));
                if let Some(buffer) = sample.buffer() {
                    if let Ok(map) = buffer.map_readable() {
                        if let Some(graph) = observer {
                            if buffer.flags().intersects(
                                gst::BufferFlags::GAP
                                    | gst::BufferFlags::CORRUPTED
                                    | gst::BufferFlags::DECODE_ONLY,
                            ) {
                                graph.state.lock().pictures.invalidate();
                            } else {
                                graph.state.lock().mux_group(map.as_slice());
                            }
                        }
                        produced.fetch_add(1, Ordering::Relaxed);
                        let chunk = ring.push(map.as_slice(), origin.elapsed().as_millis() as u64);
                        if let Some(graph) = &program {
                            graph.queued(chunk, map.as_slice());
                        }
                    } else if let Some(graph) = observer {
                        graph.state.lock().pictures.invalidate();
                    }
                } else if let Some(graph) = observer {
                    graph.state.lock().pictures.invalidate();
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

/// What one chunk's trip through the egress seam actually achieved. The three
/// concerns `egress_chunk` used to fuse into one `bool` are now distinct
/// (ADR-0009 §5): survivability is unconditional, retention belongs to the ring,
/// and only bytes accepted by the transport count for liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EgressOutcome {
    /// The live send completed.
    Sent,
    /// Disk took responsibility for the unsent bytes, possibly after a live prefix.
    Absorbed,
    /// Neither delivered nor absorbed: the chunk stays retained in the ring and is
    /// replayed once the reconnect lands.
    Failed,
    /// No disk tier: keep the unaccepted suffix at the RAM cursor.
    Partial(usize),
    /// Stop closed admission; this is not a link outage.
    Stopped,
}

impl EgressOutcome {
    /// The historical boolean this function returned before ADR-0009 §5 split the
    /// three fused concerns apart: `true` iff the chunk left the ring's
    /// responsibility. The disk-spool coordination tests assert exactly the
    /// property they always did through it; production reads the variant.
    #[cfg(test)]
    pub(crate) fn disposed(self) -> bool {
        matches!(self, Self::Sent | Self::Absorbed)
    }
}

/// Egress ONE encoded MPEG-TS chunk, from the exclusive egress worker.
///
/// Never blocking on disk I/O beyond a single synchronous segment write (sub-ms
/// for the tens-of-KB chunks mpegtsmux emits to eMMC — and the worker is the only
/// writer, so the ordering is trivially correct):
///
///   * online: send live and track the accepted prefix for disk handoff;
///   * disk spool engaged (`is_engaged`) — divert the chunk to `/data` via
///     [`DiskSpool::try_spool`], the opt-in tier BEHIND the RAM ring;
///   * a live send that fails — engage that deeper tier if it exists, and signal
///     a reconnect either way.
///
/// The caller (never the GStreamer streaming thread any more) decides what a
/// [`EgressOutcome::Failed`] means for retention; the pipeline is unaffected
/// by any of the three.
pub(crate) fn egress_chunk_guarded(
    chunk: &[u8],
    gap: bool,
    spool: Option<&DiskSpool>,
    reconnect_request: &AtomicBool,
    admit: impl Fn() -> bool,
    send: impl FnOnce() -> Option<usize>,
) -> EgressOutcome {
    if !admit() {
        return EgressOutcome::Stopped;
    }
    if let Some(s) = spool {
        if s.is_engaged() {
            let stored = s.try_spool_while(chunk, gap, &admit);
            if !admit() {
                return EgressOutcome::Stopped;
            }
            match stored {
                Ok(Some(_)) => return EgressOutcome::Absorbed,
                // Disengaged between the fast-path load and the lock (a drain just
                // caught up): the ring is empty, so fall through and send live.
                Ok(None) => {}
                Err(e) => {
                    cerastream_core::jlog!(Error, "spool write failed: {e}");
                    return EgressOutcome::Absorbed;
                }
            }
        }
    }
    if !admit() {
        return EgressOutcome::Stopped;
    }
    let Some(sent) = send() else {
        return EgressOutcome::Stopped;
    };
    if sent == 0 || sent < chunk.len() {
        if !admit() {
            return EgressOutcome::Stopped;
        }
        if let Some(s) = spool {
            s.set_engaged(true);
            let result = s.try_spool_while(&chunk[sent..], gap, &admit);
            if !admit() {
                return EgressOutcome::Stopped;
            }
            if let Err(e) = result {
                cerastream_core::jlog!(Error, "spool write failed: {e}");
            }
            reconnect_request.store(true, Ordering::Release);
            return EgressOutcome::Absorbed;
        }
        reconnect_request.store(true, Ordering::Release);
        return if sent == 0 {
            EgressOutcome::Failed
        } else {
            EgressOutcome::Partial(sent)
        };
    }
    EgressOutcome::Sent
}

#[cfg(test)]
pub(crate) fn egress_chunk(
    chunk: &[u8],
    spool: Option<&DiskSpool>,
    reconnect_request: &AtomicBool,
    send: impl FnOnce() -> bool,
) -> EgressOutcome {
    egress_chunk_guarded(
        chunk,
        false,
        spool,
        reconnect_request,
        || true,
        || Some(if send() { chunk.len() } else { 0 }),
    )
}
/// Wait briefly for the post-switch buffer so the switch gap is measured before
/// the IPC reply returns (the gap is reported on stderr for the E2E gate).
pub(crate) fn wait_switch_gap(metrics: &Arc<Mutex<SwitchMetrics>>) -> Option<f64> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        {
            let m = metrics.lock();
            if m.pending.is_none() {
                return m.last_gap_ms;
            }
        }
        if Instant::now() >= deadline {
            return metrics.lock().last_gap_ms;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bitrate_loop(
    transport: Arc<dyn Transport>,
    mut apply_bitrate: impl FnMut(u32) -> Result<(), EngineError>,
    mut recover_picture: impl FnMut(Duration),
    mut runner: BalancerRunner,
    bounds: Arc<LiveBitrateBounds>,
    bus: Option<EventBus>,
    origin: Instant,
    stop: Arc<AtomicBool>,
) {
    let interval = Duration::from_millis(20);
    let mut next = Instant::now() + interval;
    let mut last_pub = Instant::now();
    // BOTH halves are re-read every tick from the one shared word: a min-only
    // reload used to update the session and never reach the running balancer,
    // because the floor was copied in once at spawn time (see `bitrate_bounds`).
    let mut live = None;
    // libsrt counts per connection, and a live change goes on with the old one.
    let mut lost_before = None;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
        next += interval;

        recover_picture(origin.elapsed());
        let Ok(ts) = transport.stats() else {
            continue;
        };
        let stats = LinkStats {
            rtt_ms: ts.rtt_ms,
            snd_buf: ts.send_buf_pkts.unwrap_or(0).max(0) as u64,
            send_rate_mbps: ts.send_rate_mbps,
            loss: ts
                .pkt_send_loss
                .map(|total| total - *lost_before.get_or_insert(total)),
            // ACK-only totals are unavailable: peer_feedback_packets includes NAKs.
            // This reserved LinkStats field is not consumed by the parity controller.
            ack_total: 0,
        };
        let (input, _warnings) = stats.into_balancer_input(origin.elapsed().as_millis() as u64);
        let mut writer = bounds.writer.lock();
        let pending = writer.take();
        let (current, standby_ceiling) = bounds.snapshot();
        let standby = standby_ceiling.is_some();
        if pending.is_some() || live != Some((current, standby)) {
            let min = current.min_bps_i32();
            let max = current.max_bps_i32();
            if live.is_some_and(|(_, was_standby)| !was_standby && !standby) {
                if let Some(clamp) = pending.filter(|range| *range != current) {
                    runner.retune(clamp.min_bps_i32(), clamp.max_bps_i32());
                }
                runner.retune(min, max);
            } else {
                // Initial snapshot and standby transitions start a fresh run.
                runner.update_bounds(min, max);
            }
            live = Some((current, standby));
        }
        let min_kbps = current.min_kbps;
        let out = runner.step(&input);
        let target_kbps = floor_bitrate_kbps((out.new_bitrate / 1000).max(0) as u32, min_kbps);
        if let Err(error) = apply_bitrate(target_kbps) {
            cerastream_core::jlog!(Error, "bitrate control disabled: {error}");
            break;
        }
        // A live edit can publish its own event as soon as the writer is
        // released. Publish this tick first, before potentially slow pacing.
        if now.duration_since(last_pub) >= Duration::from_millis(1000) {
            last_pub = now;
            if let Some(bus) = &bus {
                bus.publish(Event::SrtStats {
                    seq: 0,
                    rtt_ms: ts.rtt_ms,
                    send_buffer: i64::from(ts.send_buf_pkts.unwrap_or(0)),
                    pkt_loss: ts.pkt_send_loss.unwrap_or(0) as f64,
                });
                bus.publish(Event::Bitrate {
                    seq: 0,
                    current_bitrate: target_kbps,
                    max_bitrate: standby_ceiling.unwrap_or(current.max_kbps),
                });
            }
        }
        drop(writer);
        // SRT paces at 1.2 x max(floor, measured input). Following the target down
        // keeps a weak bond's retransmissions within what the controller allows.
        transport.set_input_rate_floor(target_kbps);
    }
}

pub(crate) fn bus_loop(
    gst_bus: gst::Bus,
    bus: Option<EventBus>,
    levels: StreamingLevelTap,
    capture_errors: CaptureErrorRouter,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let Some(msg) = gst_bus.timed_pop(gst::ClockTime::from_mseconds(200)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Latency(_) => {
                // A microphone can start reporting its delay after PLAYING.
                // Other messages include video legs in the middle of removal.
                let Some(input) = msg.src().and_then(|s| s.downcast_ref::<gst_app::AppSrc>())
                else {
                    continue;
                };
                if !input.is_live()
                    || !input.caps().is_some_and(|caps| {
                        caps.structure(0).is_some_and(|s| s.name() == "audio/x-raw")
                    })
                {
                    continue;
                }
                let parents = std::iter::successors(input.parent(), |obj| obj.parent());
                if let Some(program) = parents
                    .filter_map(|obj| obj.downcast::<gst::Pipeline>().ok())
                    .find(|pipeline| pipeline.bus().as_ref() == Some(&gst_bus))
                {
                    if let Err(error) = program.recalculate_latency() {
                        cerastream_core::jlog!(Error, "program latency: {error}");
                    }
                }
            }
            gst::MessageView::Application(note)
                if note
                    .structure()
                    .is_some_and(|s| s.has_name(super::launch_watch::INPUT_LOST)) =>
            {
                for event in capture_errors.dispatch_losses() {
                    if let Some(bus) = &bus {
                        bus.publish(event);
                    }
                }
            }
            // An error scoped to ONE capture leg, while another capture leg is
            // still live, degrades through the same teardown/tracking/notice path
            // the hotplug rebind uses (Todo 35) instead of alarming the operator
            // with a raw GStreamer string they can do nothing about. Everything
            // else — including a leg that is the only remaining real source —
            // still surfaces the generic error unchanged.
            gst::MessageView::Error(err) => {
                cerastream_core::jlog!(
                    Error,
                    "pipeline error: {} ({:?})",
                    err.error(),
                    err.debug()
                );
                for event in capture_errors.route_events(msg.src(), &err.error().to_string()) {
                    if let Some(bus) = &bus {
                        bus.publish(event);
                    }
                }
            }
            // A program EOS that was not contained by a capture boundary is
            // terminal. Ignore it if the graph has already lost authority.
            gst::MessageView::Eos(_) => {
                cerastream_core::jlog!(Info, "pipeline EOS");
                if let Some(bus) = &bus {
                    capture_errors.publish_eos(&gst_bus, bus);
                }
            }
            // The program-audio `level` tap (ADR-0007 §4's `Active` meter source).
            // This loop already owns the session bus, so it is the only place those
            // element messages can be read without a second, competing popper.
            gst::MessageView::Element(message) => {
                if message
                    .structure()
                    .is_some_and(|s| s.has_name(super::network::standby::SOUND_READY))
                {
                    // Do not wait another supervision tick to select the queued picture.
                    if let Some(event) = capture_errors.route_srt_sound() {
                        if let Some(bus) = &bus {
                            bus.publish(event);
                        }
                    }
                }
                if message
                    .structure()
                    .is_some_and(|s| s.has_name(super::network::INGEST_ENDED))
                {
                    if let Some(event) = capture_errors.route_ingest_end(msg.src()) {
                        if let Some(bus) = &bus {
                            bus.publish(event);
                        }
                    }
                }
                levels.note_message(&msg);
            }
            _ => {}
        }
    }
}

pub(crate) fn kbps_to_bps_i32(kbps: u32) -> i32 {
    i32::try_from(u64::from(kbps) * 1000).unwrap_or(i32::MAX)
}

pub(crate) fn bitrate_config(
    cfg: &Config,
    min_kbps: u32,
    max_kbps: u32,
    algo: BalancerAlgorithm,
) -> BitrateConfig {
    BitrateConfig {
        min_bitrate: min_kbps as i32,
        max_bitrate: max_kbps as i32,
        balancer: match algo {
            BalancerAlgorithm::Adaptive => BalancerKind::Adaptive,
            BalancerAlgorithm::Fixed => BalancerKind::Fixed,
            BalancerAlgorithm::Aimd => BalancerKind::Aimd,
        },
        srt_latency: cfg.srt.latency as i32,
        adaptive: AdaptiveConfig {
            incr_step: cfg.adaptive.incr_step as i32,
            decr_step: cfg.adaptive.decr_step as i32,
            incr_interval: cfg.adaptive.incr_interval as i32,
            decr_interval: cfg.adaptive.decr_interval as i32,
            loss_threshold: cfg.adaptive.loss_threshold,
        },
        aimd: AimdConfig {
            incr_step: cfg.aimd.incr_step as i32,
            decr_mult: cfg.aimd.decr_mult,
            incr_interval: cfg.aimd.incr_interval as i32,
            decr_interval: cfg.aimd.decr_interval as i32,
        },
    }
}
