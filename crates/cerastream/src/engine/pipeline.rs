//! Program-leg builder, appsink egress callback, switch-gap metering, and the
//! bitrate/bus control loops, extracted from the engine facade (E5, no behavior
//! change).

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;

use cerastream_bitrate::{
    AdaptiveConfig, AimdConfig, BalancerKind, BalancerRunner, Config as BitrateConfig, LinkStats,
};
use cerastream_core::config::Config;
use cerastream_core::liveness::FrameLiveness;
use cerastream_core::preview::AudioLevel;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{BalancerAlgorithm, StreamState};
use cerastream_ipc::EventBus;
use cerastream_transport::Transport;

use crate::spool::DiskSpool;

use super::capture_rebind::bus_error::CaptureErrorRouter;
use super::encode::{floor_bitrate_kbps, link, make};
use super::meter_bridge::StreamingLevelTap;
use super::SwitchMetrics;

pub(crate) fn build_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: &gst::Caps,
    index: usize,
    pattern: &str,
) -> Result<gst::Pad, EngineError> {
    let src = make("videotestsrc")?;
    src.set_property("is-live", true);
    src.set_property_from_str("pattern", pattern);
    let convert = make("videoconvert")?;
    let scale = make("videoscale")?;
    let rate = make("videorate")?;
    let capsfilter = make("capsfilter")?;
    capsfilter.set_property("caps", caps);
    let queue = make("queue")?;

    let chain = [&src, &convert, &scale, &rate, &capsfilter, &queue];
    for e in chain {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add leg element: {err}")))?;
    }
    link(&src, &convert)?;
    link(&convert, &scale)?;
    link(&scale, &rate)?;
    link(&rate, &capsfilter)?;
    link(&capsfilter, &queue)?;

    let sink_pad = switch
        .request_pad_simple("sink_%u")
        .ok_or_else(|| EngineError::Internal("fallbackswitch denied a sink pad".to_string()))?;
    sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
    let queue_src = queue
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("queue has no src pad".to_string()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link leg into switch: {e}")))?;
    Ok(sink_pad)
}

/// Meter the ≤2-frame switch gap: a buffer probe on the realized switcher's src
/// pad records the inter-buffer gap across a pending manual switch (the same
/// probe the hand-built terminal installed).
pub(crate) fn attach_switch_metrics(
    switch: &gst::Element,
    metrics: &Arc<Mutex<SwitchMetrics>>,
) -> Result<(), EngineError> {
    let switch_src = switch
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("fallbackswitch has no src pad".to_string()))?;
    let meter = Arc::clone(metrics);
    switch_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let now = Instant::now();
        let mut m = meter.lock();
        if let Some((target, pre)) = m.pending.take() {
            let _ = target;
            m.last_gap_ms = Some(now.duration_since(pre).as_secs_f64() * 1000.0);
        }
        m.last_buffer = Some(now);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

pub(crate) fn attach_appsink(
    sink: &gst::Element,
    transport: &Arc<dyn Transport>,
    liveness: Arc<FrameLiveness>,
    reconnect_request: Arc<AtomicBool>,
    origin: Instant,
    spool: Option<Arc<DiskSpool>>,
) -> Result<(), EngineError> {
    let appsink = sink
        .clone()
        .dynamic_cast::<gst_app::AppSink>()
        .map_err(|_| EngineError::Internal("program sink is not an AppSink".to_string()))?;
    appsink.set_property("emit-signals", false);
    appsink.set_property("sync", false);

    let tx = Arc::clone(transport);
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    if let Ok(map) = buffer.map_readable() {
                        if egress_chunk(
                            map.as_slice(),
                            tx.as_ref(),
                            spool.as_deref(),
                            &reconnect_request,
                        ) {
                            liveness.record(origin.elapsed().as_millis() as u64);
                        } else {
                            return Err(gst::FlowError::Error);
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

/// Egress one encoded MPEG-TS chunk from the appsink, never blocking on disk I/O
/// beyond a single synchronous segment write (sub-ms for the tens-of-KB chunks
/// mpegtsmux emits to eMMC — cheaper than threading it off and the GStreamer
/// streaming thread stays the only writer, so the ordering is trivially correct):
///
///   * online (or no spool) — the common case, a single relaxed atomic load then
///     the unchanged `transport.send`;
///   * all links down (`is_engaged`) — divert the chunk to `/data` via
///     [`DiskSpool::try_spool`] instead of dropping it;
///   * a live send that fails — "all links down" detection: engage the ring,
///     divert THIS chunk, and signal the supervisor to reconnect.
///
/// Returns `true` when the appsink should report flow success (`Ok`) and record a
/// frame-liveness tick — true whenever the chunk was sent OR spooled, so the
/// watchdog sees the unit as alive-just-buffering. It is `false` only when a send
/// failed and there is no spool to absorb it (the legacy reconnect-and-error
/// path), so liveness stalls and the watchdog/systemd backstop owns recovery.
pub(crate) fn egress_chunk(
    chunk: &[u8],
    transport: &dyn Transport,
    spool: Option<&DiskSpool>,
    reconnect_request: &AtomicBool,
) -> bool {
    if let Some(s) = spool {
        if s.is_engaged() {
            match s.try_spool(chunk) {
                Ok(Some(_)) => return true,
                // Disengaged between the fast-path load and the lock (a drain just
                // caught up): the ring is empty, so fall through and send live.
                Ok(None) => {}
                Err(e) => {
                    eprintln!("spool write failed: {e}");
                    return true;
                }
            }
        }
    }
    if let Err(e) = transport.send(chunk) {
        eprintln!("transport send failed: {e}");
        reconnect_request.store(true, Ordering::Release);
        if let Some(s) = spool {
            s.set_engaged(true);
            let _ = s.try_spool(chunk);
            return true;
        }
        return false;
    }
    true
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
    mut apply_bitrate: impl FnMut(u32),
    mut runner: BalancerRunner,
    max_bps: Arc<AtomicI32>,
    min_bps: i32,
    bus: Option<EventBus>,
    origin: Instant,
    stop: Arc<AtomicBool>,
) {
    let min_kbps = (min_bps / 1000).max(0) as u32;
    let interval = Duration::from_millis(20);
    let mut next = Instant::now() + interval;
    let mut last_pub = Instant::now();
    let mut last_max = max_bps.load(Ordering::Relaxed);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
        next += interval;

        let cur_max = max_bps.load(Ordering::Relaxed);
        if cur_max != last_max {
            runner.update_bounds(min_bps, cur_max);
            last_max = cur_max;
        }

        let Ok(ts) = transport.stats() else {
            continue;
        };
        let stats = LinkStats {
            rtt_ms: ts.rtt_ms,
            snd_buf: ts.send_buf_pkts.unwrap_or(0).max(0) as u64,
            send_rate_mbps: ts.send_rate_mbps,
            loss: ts.pkt_send_loss,
            ack_total: 0,
        };
        let (input, _warnings) = stats.into_balancer_input(origin.elapsed().as_millis() as u64);
        let out = runner.step(&input);
        let target_kbps = floor_bitrate_kbps((out.new_bitrate / 1000).max(0) as u32, min_kbps);
        apply_bitrate(target_kbps);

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
                    max_bitrate: (cur_max / 1000).max(0) as u32,
                });
            }
        }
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
            // An error scoped to ONE capture leg, while another capture leg is
            // still live, degrades through the same teardown/tracking/notice path
            // the hotplug rebind uses (Todo 35) instead of alarming the operator
            // with a raw GStreamer string they can do nothing about. Everything
            // else — including a leg that is the only remaining real source —
            // still surfaces the generic error unchanged.
            gst::MessageView::Error(err) => {
                eprintln!("pipeline error: {} ({:?})", err.error(), err.debug());
                let publish = capture_errors.route(msg.src(), &err.error().to_string());
                if let (Some(bus), Some(event)) = (&bus, publish) {
                    bus.publish(event);
                }
            }
            // End-of-stream: the active source ended (capture unplugged, ingest
            // drained, upstream EOS). Surface it as a terminal status so subscribers
            // stop waiting on a feed that produces no further frames. Emit-only —
            // teardown/reconnect stays the supervisor's call (ADR-0002).
            gst::MessageView::Eos(_) => {
                eprintln!("pipeline EOS: active source ended");
                if let Some(bus) = &bus {
                    bus.publish(Event::status(StreamState::Idle, false, None));
                }
            }
            // The program-audio `level` tap (ADR-0007 §4's `Active` meter source).
            // This loop already owns the session bus, so it is the only place those
            // element messages can be read without a second, competing popper.
            gst::MessageView::Element(_) => {
                if let Some(level) = msg.structure().and_then(AudioLevel::from_structure) {
                    levels.note(level);
                }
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
