//! The three bounded drains aim to end on an access-unit boundary when
//! send admission stays open.
//!
//! What is provable WITHOUT hardware, and is proven here: that EOS actually
//! travels the graph and reaches the program sink before anything is torn down,
//! that the muxer flushes bytes it was holding when it does, and that each drain
//! is bounded, short-circuits when there is nothing to wait for, and never turns a
//! stop into an unbounded wait. What is NOT provable here is the decoder-visible
//! consequence — a real recording whose final access unit is complete — which is a
//! media property and is proven on the board with `ffmpeg -xerror`.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use cerastream_testkit::skip;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use crate::engine::egress::EgressHandles;
use crate::engine::hardware::VIDEO_SWITCH_NAME;
use crate::engine::teardown::{
    drain_egress_ring, drain_pipeline_eos, drain_program_eos, drain_send_buffer, DrainOutcome,
    EosUnconfirmed, DRAIN_EOS_MS, DRAIN_RING_MS, DRAIN_SEND_BUFFER_MS,
};
use crate::engine::PROGRAM_LEVEL_ELEMENT;

fn init_gst() {
    let _ = gst::init();
}

fn have(factory: &str) -> bool {
    init_gst();
    gst::ElementFactory::find(factory).is_some()
}

/// A transport whose reported send-buffer depth the test owns outright.
struct DepthTransport {
    depth: Arc<AtomicI32>,
    reports_depth: bool,
    stats_ok: bool,
    polls: Arc<AtomicUsize>,
}

impl DepthTransport {
    fn draining(from: i32) -> (Self, Arc<AtomicI32>, Arc<AtomicUsize>) {
        let depth = Arc::new(AtomicI32::new(from));
        let polls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                depth: Arc::clone(&depth),
                reports_depth: true,
                stats_ok: true,
                polls: Arc::clone(&polls),
            },
            depth,
            polls,
        )
    }
}

impl Transport for DepthTransport {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        if !self.stats_ok {
            return Err(TransportError::NotConnected);
        }
        Ok(TransportStats {
            rtt_ms: 1.0,
            send_rate_mbps: 1.0,
            send_buf_pkts: self
                .reports_depth
                .then(|| self.depth.load(Ordering::Relaxed)),
            pkt_send_loss: None,
            peer_feedback_packets: None,
        })
    }

    fn stop(&self) {}
}

// ---------------------------------------------------------------------------
// Stage 3 — the SRT send buffer
// ---------------------------------------------------------------------------

#[test]
fn the_send_buffer_drain_returns_as_soon_as_the_peer_has_acknowledged_everything() {
    let (transport, depth, polls) = DepthTransport::draining(4);
    let drop_to_zero = {
        let depth = Arc::clone(&depth);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            depth.store(0, Ordering::Relaxed);
        })
    };
    let started = Instant::now();
    let outcome = drain_send_buffer(&transport, Duration::from_millis(DRAIN_SEND_BUFFER_MS));
    let elapsed = started.elapsed();
    drop_to_zero.join().expect("helper thread");

    assert_eq!(outcome, DrainOutcome::Complete);
    assert!(
        polls.load(Ordering::Relaxed) > 1,
        "a non-empty send buffer must actually be polled, not assumed drained"
    );
    assert!(
        elapsed < Duration::from_millis(DRAIN_SEND_BUFFER_MS),
        "the drain must return on the condition, not on its deadline (took {elapsed:?})"
    );
}

#[test]
fn the_send_buffer_drain_is_bounded_when_the_peer_never_acknowledges() {
    let (transport, _depth, _polls) = DepthTransport::draining(9);
    let deadline = Duration::from_millis(60);
    let started = Instant::now();
    let outcome = drain_send_buffer(&transport, deadline);
    let elapsed = started.elapsed();

    assert_eq!(outcome, DrainOutcome::TimedOut);
    assert!(
        elapsed >= deadline && elapsed < deadline * 6,
        "a stuck send buffer must cost its deadline and no more (took {elapsed:?})"
    );
}

#[test]
fn a_transport_with_no_send_buffer_signal_is_skipped_rather_than_waited_on() {
    // RTMP and RIST both report `send_buf_pkts: None` — there is nothing to wait
    // for, and spending the deadline on them would slow every non-SRT stop.
    let transport = DepthTransport {
        depth: Arc::new(AtomicI32::new(7)),
        reports_depth: false,
        stats_ok: true,
        polls: Arc::new(AtomicUsize::new(0)),
    };
    let started = Instant::now();
    let outcome = drain_send_buffer(&transport, Duration::from_millis(DRAIN_SEND_BUFFER_MS));
    assert_eq!(
        outcome,
        DrainOutcome::Skipped("transport reports no send-buffer depth")
    );
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn an_already_dead_socket_is_skipped_rather_than_waited_on() {
    let transport = DepthTransport {
        depth: Arc::new(AtomicI32::new(7)),
        reports_depth: true,
        stats_ok: false,
        polls: Arc::new(AtomicUsize::new(0)),
    };
    let started = Instant::now();
    let outcome = drain_send_buffer(&transport, Duration::from_millis(DRAIN_SEND_BUFFER_MS));
    assert_eq!(
        outcome,
        DrainOutcome::Skipped("transport stats unavailable")
    );
    assert!(started.elapsed() < Duration::from_millis(50));
}

// ---------------------------------------------------------------------------
// Stage 2 — the catch-up ring's unsent tail
// ---------------------------------------------------------------------------

#[test]
fn the_ring_drain_waits_for_the_queued_tail_and_returns_when_it_is_gone() {
    let handles = EgressHandles::for_session(2_000, 6_000_000);
    handles.ring.push(&[0u8; 512], 0);
    handles.ring.push(&[1u8; 512], 0);
    assert_eq!(handles.ring.stats().backlog_chunks, 2);

    let worker = {
        let handles = handles.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            std::thread::sleep(Duration::from_millis(15));
            while let Some(pending) = handles.ring.next_unsent(&mut buf, Duration::from_millis(5)) {
                handles.ring.commit_sent(pending.seq);
            }
        })
    };

    let started = Instant::now();
    let outcome = drain_egress_ring(&handles, Duration::from_millis(DRAIN_RING_MS));
    let elapsed = started.elapsed();
    handles.ring.close();
    worker.join().expect("worker thread");

    assert_eq!(outcome, DrainOutcome::Complete);
    assert_eq!(handles.ring.stats().backlog_chunks, 0);
    assert!(
        elapsed >= Duration::from_millis(10),
        "the drain must have actually waited for the tail (took {elapsed:?})"
    );
    assert!(elapsed < Duration::from_millis(DRAIN_RING_MS));
}

#[test]
fn a_finished_worker_with_backlog_cannot_complete_the_drain() {
    let handles = EgressHandles::for_session(2_000, 6_000_000);
    handles.ring.push(&[0; 512], 0);
    handles.finished.store(true, Ordering::Release);

    assert_eq!(
        drain_egress_ring(&handles, Duration::ZERO),
        DrainOutcome::Skipped("worker exited with backlog")
    );
    assert_eq!(handles.ring.stats().backlog_chunks, 1);
}

#[test]
fn a_finished_worker_with_no_unsent_chunks_completes_the_drain() {
    let handles = EgressHandles::for_session(2_000, 6_000_000);
    handles.ring.push(&[0; 512], 0);
    let pending = handles
        .ring
        .next_unsent(&mut Vec::new(), Duration::ZERO)
        .unwrap();
    handles.ring.commit_sent(pending.seq);
    handles.finished.store(true, Ordering::Release);

    assert_eq!(handles.ring.stats().retained_chunks, 1);
    assert_eq!(
        drain_egress_ring(&handles, Duration::ZERO),
        DrainOutcome::Complete
    );
}

#[test]
fn the_ring_drain_is_bounded_when_nothing_is_consuming() {
    let handles = EgressHandles::for_session(2_000, 6_000_000);
    handles.ring.push(&[0u8; 512], 0);
    let deadline = Duration::from_millis(60);
    let started = Instant::now();
    let outcome = drain_egress_ring(&handles, deadline);
    let elapsed = started.elapsed();

    assert_eq!(outcome, DrainOutcome::TimedOut);
    assert!(
        elapsed >= deadline && elapsed < deadline * 6,
        "a stalled ring must cost its deadline and no more (took {elapsed:?})"
    );
}

#[test]
fn a_stop_during_an_outage_is_not_slowed_by_the_ring_drain() {
    // Nothing is leaving the socket while egress is down or the reconnect window
    // is spent, so waiting only spends the budget — this is what keeps a stop
    // during an outage exactly as fast as it was before the drain existed.
    for (label, arm) in [
        ("egress is down", "down"),
        ("reconnect window spent", "terminal"),
    ] {
        let handles = EgressHandles::for_session(2_000, 6_000_000);
        handles.ring.push(&[0u8; 512], 0);
        match arm {
            "down" => handles.down.store(true, Ordering::Release),
            _ => handles.terminal.store(true, Ordering::Release),
        }
        let started = Instant::now();
        let outcome = drain_egress_ring(&handles, Duration::from_millis(DRAIN_RING_MS));
        assert_eq!(outcome, DrainOutcome::Skipped(label));
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}

#[test]
fn the_ring_drain_does_not_skip_a_pending_reconnect_result() {
    let handles = EgressHandles::for_session(2_000, 6_000_000);
    handles.ring.push(&[0u8; 512], 0);
    handles.down.store(true, Ordering::Release);
    handles.reconnect_in_flight.store(true, Ordering::Release);
    assert_eq!(
        drain_egress_ring(&handles, Duration::ZERO),
        DrainOutcome::TimedOut,
        "a socket can already be usable while egress still reports down"
    );
}

// ---------------------------------------------------------------------------
// Stage 1 — the EOS flush
// ---------------------------------------------------------------------------

struct EosFixture {
    pipeline: gst::Pipeline,
    sink: gst::Element,
    bytes: Arc<AtomicUsize>,
}

impl EosFixture {
    /// `videotestsrc → x264enc → mpegtsmux → appsink`: the shape of the real
    /// program tail, so the muxer and the encoder both hold state that ONLY an
    /// EOS makes them release.
    fn muxed() -> Option<Self> {
        if !have("videotestsrc") || !have("x264enc") || !have("mpegtsmux") || !have("appsink") {
            return None;
        }
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=false ! video/x-raw,width=64,height=64,framerate=30/1 \
             ! x264enc key-int-max=30 ! mpegtsmux name=mux ! appsink name=sink sync=false",
        )
        .ok()?
        .downcast::<gst::Pipeline>()
        .ok()?;
        let sink = pipeline.by_name("sink")?;
        let appsink = sink.clone().downcast::<gst_app::AppSink>().ok()?;
        let bytes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&bytes);
        appsink.set_property("emit-signals", false);
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(buffer) = sample.buffer() {
                        counter.fetch_add(buffer.size(), Ordering::Relaxed);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Some(Self {
            pipeline,
            sink,
            bytes,
        })
    }

    fn play_until_flowing(&self) -> bool {
        if self.pipeline.set_state(gst::State::Playing).is_err() {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.bytes.load(Ordering::Relaxed) > 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

impl Drop for EosFixture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[test]
fn the_eos_flush_reaches_the_program_sink_and_releases_what_the_mux_was_holding() {
    let Some(fixture) = EosFixture::muxed() else {
        skip!("videotestsrc/x264enc/mpegtsmux/appsink not installed");
        return;
    };
    if !fixture.play_until_flowing() {
        skip!("fixture pipeline never produced a sample");
        return;
    }

    let appsink = fixture
        .sink
        .clone()
        .downcast::<gst_app::AppSink>()
        .expect("fixture sink is an appsink");
    assert!(
        !appsink.is_eos(),
        "a live pipeline must not already be at EOS — the fixture would prove nothing"
    );

    let before = fixture.bytes.load(Ordering::Relaxed);
    let outcome = drain_pipeline_eos(
        &fixture.pipeline,
        &fixture.sink,
        Instant::now() + Duration::from_millis(DRAIN_EOS_MS),
    )
    .expect("dispatch EOS");
    let after = fixture.bytes.load(Ordering::Relaxed);

    assert_eq!(
        outcome,
        DrainOutcome::Complete,
        "EOS must reach the program sink inside the flush budget"
    );
    assert!(appsink.is_eos());
    assert!(
        after > before,
        "the EOS flush must release the bytes the encoder and muxer were holding \
         ({before} -> {after}); without it they are discarded by the NULL transition"
    );
}

#[test]
fn the_eos_flush_is_bounded_when_the_graph_cannot_complete_it() {
    init_gst();
    // A pipeline that is not even PLAYING cannot carry an EOS to its sink; the
    // drain must give up on its deadline rather than park the whole teardown.
    let Some(sink) = gst::ElementFactory::make("appsink").build().ok() else {
        skip!("appsink not installed");
        return;
    };
    let src = gst::ElementFactory::make("fakesrc")
        .property("num-buffers", 0i32)
        .build()
        .expect("fakesrc is a core element");
    let pipeline = gst::Pipeline::new();
    pipeline.add_many([&src, &sink]).expect("add");
    src.link(&sink).expect("link");

    let appsink = sink
        .clone()
        .downcast::<gst_app::AppSink>()
        .expect("appsink downcast");
    // An unstarted appsink answers `is_eos()` truthfully only once it has run, so
    // pin the precondition rather than assuming it.
    if appsink.is_eos() {
        let outcome =
            drain_pipeline_eos(&pipeline, &sink, Instant::now() + Duration::from_millis(40))
                .expect("dispatch EOS");
        assert_eq!(
            outcome,
            DrainOutcome::Skipped("program sink already at EOS"),
            "a sink that can produce nothing is skipped, never waited on"
        );
        return;
    }
    let deadline = Duration::from_millis(40);
    let started = Instant::now();
    let outcome = drain_pipeline_eos(&pipeline, &sink, started + deadline).expect("dispatch EOS");
    let elapsed = started.elapsed();
    assert!(
        matches!(outcome, DrainOutcome::TimedOut | DrainOutcome::Skipped(_)),
        "unexpected outcome {outcome:?}"
    );
    assert!(elapsed < deadline * 6, "took {elapsed:?}");
    let _ = pipeline.set_state(gst::State::Null);
}

#[test]
fn a_program_sink_that_is_not_an_appsink_is_skipped_rather_than_waited_on() {
    init_gst();
    let pipeline = gst::Pipeline::new();
    let sink = gst::ElementFactory::make("fakesink")
        .build()
        .expect("fakesink is a core element");
    let started = Instant::now();
    let outcome = drain_pipeline_eos(
        &pipeline,
        &sink,
        started + Duration::from_millis(DRAIN_EOS_MS),
    )
    .expect("dispatch EOS");
    assert_eq!(
        outcome,
        DrainOutcome::Skipped("program sink is not an appsink")
    );
    assert!(started.elapsed() < Duration::from_millis(50));
}

// ---------------------------------------------------------------------------
// The budgets themselves
// ---------------------------------------------------------------------------

/// Upper bound for an event that must happen; never a delay.
const BOUND: Duration = Duration::from_secs(30);

/// A program behind its switches, fed by the test. A pad behaves the same whatever its
/// element is, so an `identity` stands for each switch.
struct Switched {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    input: gst::Pad,
}

impl Drop for Switched {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn caps(width: i32) -> gst::Event {
    let caps = gst::Caps::builder("video/x-raw").field("width", width);
    gst::event::Caps::new(&caps.build())
}

impl Switched {
    fn playing() -> Self {
        init_gst();
        let pipeline = gst::parse::launch(&format!(
            "identity name={VIDEO_SWITCH_NAME} ! appsink name=sink sync=false async=false wait-on-eos=false \
             identity name=sound ! queue name=entry ! identity name={PROGRAM_LEVEL_ELEMENT} \
             ! fakesink sync=false async=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast().unwrap();
        let input = gst::Pad::new(gst::PadDirection::Src);
        let switch = pipeline.by_name(VIDEO_SWITCH_NAME).unwrap();
        input.link(&switch.static_pad("sink").unwrap()).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        input.set_active(true).unwrap();
        assert!(input.push_event(gst::event::StreamStart::new("picture")));
        assert!(input.push_event(caps(1)));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        assert!(input.push_event(gst::event::Segment::new(&segment)));
        Self {
            pipeline,
            sink,
            input,
        }
    }

    fn drain(&self, limit: Duration) -> Result<DrainOutcome, EosUnconfirmed> {
        drain_program_eos(
            &self.pipeline,
            self.sink.upcast_ref(),
            Instant::now() + limit,
        )
    }

    /// Hold the first match on its way into the program sink until told to go on.
    fn hold(
        &self,
        mask: gst::PadProbeType,
        held: impl Fn(&gst::PadProbeInfo) -> bool + Send + Sync + 'static,
    ) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (enter, entered) = mpsc::channel();
        let (resume, resumed) = mpsc::channel::<()>();
        let resumed = parking_lot::Mutex::new(resumed);
        let entry = self.sink.static_pad("sink").unwrap();
        entry.add_probe(mask, move |_, info| {
            if !held(info) {
                return gst::PadProbeReturn::Ok;
            }
            let _ = enter.send(());
            let _ = resumed.lock().recv();
            gst::PadProbeReturn::Remove
        });
        (entered, resume)
    }

    fn push_in_background(&self) -> std::thread::JoinHandle<()> {
        let input = self.input.clone();
        std::thread::spawn(move || {
            let _ = input.push(gst::Buffer::new());
        })
    }

    fn ended(&self) -> bool {
        let entry = self.sink.static_pad("sink").unwrap();
        entry.sticky_event::<gst::event::Eos>(0).is_some()
    }
}

/// An event the ended program refuses would be sent again ahead of the next buffer, and
/// tell the queue in front of the switch that the program has ended.
#[test]
fn nothing_that_follows_the_end_of_the_program_reaches_it() {
    let program = Switched::playing();
    let outcome = program.drain(Duration::from_millis(DRAIN_EOS_MS));
    assert!(matches!(outcome, Ok(DrainOutcome::Complete)), "{outcome:?}");

    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_start(gst::ClockTime::SECOND);
    for event in [
        gst::event::Tag::new(gst::TagList::new()),
        caps(2),
        gst::event::Segment::new(&segment),
        gst::event::StreamStart::new("another picture"),
        gst::event::FlushStart::new(),
        gst::event::FlushStop::new(true),
    ] {
        let kind = event.type_();
        program.input.push_event(event);
        if kind != gst::EventType::FlushStart && kind != gst::EventType::FlushStop {
            let taken = program.input.push(gst::Buffer::new());
            assert_eq!(taken, Ok(gst::FlowSuccess::Ok), "after {kind:?}");
        }
        assert!(program.sink.is_eos(), "after {kind:?}");
    }
}

#[test]
fn an_end_that_never_got_its_turn_is_called_off() {
    let program = Switched::playing();
    let (entered, resume) = program.hold(gst::PadProbeType::BUFFER, |_| true);
    let push = program.push_in_background();
    entered.recv_timeout(BOUND).expect("the output is busy");
    let outcome = program.drain(Duration::from_millis(50));
    assert!(matches!(outcome, Ok(DrainOutcome::TimedOut)), "{outcome:?}");

    // The output runs what waits for it before this push returns.
    resume.send(()).unwrap();
    push.join().unwrap();
    assert!(
        !program.ended(),
        "the graph may be on its way to NULL by now"
    );
}

#[test]
fn an_end_on_its_way_holds_the_receipt() {
    let program = Switched::playing();
    let (entered, resume) = program.hold(gst::PadProbeType::BUFFER, |_| true);
    let (ending, finish) = program.hold(gst::PadProbeType::EVENT_DOWNSTREAM, |info| {
        info.event()
            .is_some_and(|event| event.type_() == gst::EventType::Eos)
    });
    // The sound ends right after the picture has been told to.
    let sound = program.pipeline.by_name("entry").unwrap();
    sound.static_pad("sink").unwrap().add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, _| {
            let _ = resume.send(());
            gst::PadProbeReturn::Ok
        },
    );
    let push = program.push_in_background();
    entered.recv_timeout(BOUND).expect("the output is busy");
    let outcome = program.drain(Duration::from_secs(2));
    ending.recv_timeout(BOUND).expect("the end is on its way");
    let Err(EosUnconfirmed::Held(receipt)) = outcome else {
        let _ = finish.send(());
        panic!("the end still runs in the graph: {outcome:?}");
    };
    assert!(receipt.try_recv().is_err());
    finish.send(()).unwrap();
    receipt.recv_timeout(BOUND).expect("the end is over");
    push.join().unwrap();
}

#[test]
fn the_three_drain_budgets_stay_inside_the_measured_live_switch_time() {
    // A live source switch / composition disable runs this same unwind and was
    // measured end to end at 1.991 s on real hardware. The three ceilings bound
    // what a PATHOLOGICAL stop adds to that; the healthy path returns on its
    // condition and costs a fraction of it (measured: 136-304 ms total, all of it
    // the EOS flush, with the ring and send-buffer stages at 0 ms). The sum must
    // stay far enough below 1.991 s that even the worst case is not a regression.
    let total = DRAIN_EOS_MS + DRAIN_RING_MS + DRAIN_SEND_BUFFER_MS;
    assert!(
        total <= 1_100,
        "the worst-case stop tail grew to {total} ms; that is a live-switch regression"
    );
}

#[test]
fn the_configured_tail_waits_and_egress_join_fit_the_teardown_budget() {
    // The same unwind runs inside `teardown_bounded`, whose budget CeraUI's
    // orchestrator sizes its own timeout from. The egress join already spends most
    // of it, so the drains must fit in what is left or an overrun becomes a
    // terminal transaction instead of a slower one.
    let declared = crate::engine::change_policy::ChangeDeadlines::PRODUCTION.teardown_ms;
    let worst = crate::engine::egress::EGRESS_JOIN_DEADLINE_MS
        + DRAIN_EOS_MS
        + DRAIN_RING_MS
        + DRAIN_SEND_BUFFER_MS;
    assert!(
        worst < declared,
        "configured waits sum to {worst} ms against the {declared} ms teardown budget"
    );
}
