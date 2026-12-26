use super::*;

#[test]
fn skip_count_reports_each_discard_without_counting_polls() {
    // Given two separate backlogs that will age out within one session.
    gst::init().unwrap();
    let session = Session::fake(Arc::new(LinkTransport::new(false)));
    let ring = &session.egress.ring;
    assert_eq!(session.active_encode().skip_to_live, Some(0));
    for (produced_ms, expected) in [(0, 1), (10_000, 2)] {
        ring.push(&ts_chunk(1), produced_ms);
        ring.push(&ts_chunk(2), produced_ms + 1);
        // When the oldest chunk exceeds the window, then one decision is counted.
        assert!(!ring.skip_to_live(produced_ms + 2_000));
        assert!(ring.skip_to_live(produced_ms + 2_001));
        assert!(!ring.skip_to_live(produced_ms + 2_002));
        assert_eq!(session.active_encode().skip_to_live, Some(expected));
    }
}

#[test]
fn capacity_eviction_does_not_report_an_age_based_skip() {
    // Given a ring too small to retain both chunks.
    gst::init().unwrap();
    let mut session = Session::fake(Arc::new(LinkTransport::new(false)));
    session.egress.ring = Arc::new(CatchUpRing::new(2_000, PAYLOAD_FULL as u64));
    session.egress.ring.push(&ts_chunk(1), 0);
    // When the producer evicts unsent content for capacity, then no skip is reported.
    session.egress.ring.push(&ts_chunk(2), 1);
    assert_eq!(session.egress.ring.stats().dropped_unsent, 1);
    assert_eq!(session.active_encode().skip_to_live, Some(0));
}

#[test]
fn passthrough_reports_skips_without_encoder_health_and_replacement_resets() {
    // Given a passthrough session with no encoder-property instrumentation.
    gst::init().unwrap();
    let session = Session::fake_passthrough(Arc::new(LinkTransport::new(false)));
    session.egress.ring.push(&ts_chunk(1), 0);
    // When its backlog ages out, then transport telemetry exists independently.
    assert!(session.egress.ring.skip_to_live(2_001));
    let report = session.active_encode();
    assert_eq!(report.skip_to_live, Some(1));
    assert_eq!(report.encoder_restarts, None);
    let replacement = Session::fake_passthrough(Arc::new(LinkTransport::new(false)));
    assert_eq!(replacement.active_encode().skip_to_live, Some(0));
}

#[test]
fn each_outage_counts_as_one_skip() {
    let ring = CatchUpRing::new(2_000, 4 * PAYLOAD_FULL as u64);
    let mut chunk = Vec::new();
    for (start_ms, outages) in [(0, 1), (10_000, 2)] {
        // Given a second of media every second while there is no connection.
        for second in 0..4_u8 {
            ring.push(&ts_chunk(second), start_ms + u64::from(second) * 1_000);
        }
        ring.mark_outage();
        // When one after the other ages out, then only the first is counted.
        assert!(ring.skip_to_live(start_ms + 2_001));
        assert!(!ring.skip_to_live(start_ms + 3_001));
        let stats = ring.stats();
        assert_eq!(
            (stats.dropped_unsent, stats.skip_to_live),
            (2 * outages, outages)
        );
        // And the next outage counts again once media was sent.
        while let Some(next) = ring.next_unsent(&mut chunk, Duration::ZERO) {
            ring.commit_sent(next.seq);
        }
    }
}

/// The production worker on a virtual clock.
struct Outage {
    h: Harness,
    clock: Arc<AtomicU64>,
    worker: thread::JoinHandle<()>,
}

const LIMIT: Duration = Duration::from_secs(5);

impl Outage {
    fn new() -> Self {
        gst::init().unwrap();
        let h = Harness::new(true, None, None);
        let clock = Arc::new(AtomicU64::new(0));
        let mut worker = h.worker();
        worker.ctx.clock = Some(clock.clone());
        let worker = thread::spawn(move || egress_loop(worker));
        Self { h, clock, worker }
    }

    fn encode(&self, seed: u8, now_ms: u64) {
        self.clock.store(now_ms, Ordering::Relaxed);
        self.h.ring.push(&ts_chunk(seed), now_ms);
    }

    /// When the worker tries to connect again, once that is after `now_ms`.
    fn retry_after(&self, now_ms: u64) -> u64 {
        let mut at = None;
        assert!(wait_until(LIMIT, || {
            let inner = self.h.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            at = session.reconnect.next_attempt_at_ms();
            at.is_some_and(|at| at > now_ms)
        }));
        at.unwrap()
    }

    /// All media sent by `now_ms`, once it is `chunks` and the worker went round again.
    fn sent_by(&self, now_ms: u64, chunks: usize) -> Vec<Vec<u8>> {
        self.clock.store(now_ms, Ordering::Relaxed);
        let media = |chunk: &Vec<u8>| chunk.len() == PAYLOAD_FULL;
        let sent = || -> Vec<_> { self.h.link.sent().into_iter().filter(media).collect() };
        assert!(
            wait_until(LIMIT, || sent().len() >= chunks),
            "{} of {chunks} chunks at {now_ms} ms",
            sent().len()
        );
        let reads = || self.h.link.stats_reads.load(Ordering::Relaxed);
        let before = reads();
        assert!(wait_until(LIMIT, || reads() >= before + 3));
        sent()
    }
}

#[test]
fn a_replaced_connection_gets_what_was_encoded_during_the_break() {
    // Given a re-encoded stream that sent two pictures before the receiver went away.
    let o = Outage::new();
    o.encode(1, 0);
    o.encode(2, 0);
    o.encode(3, 1_000);
    o.sent_by(1_000, 3);
    o.h.link.set_up(false);
    o.encode(4, 1_500);
    let back = o.retry_after(1_500);
    // When it is back once the first picture has left the 2 s window.
    o.h.link.set_up(true);
    for (now_ms, chunks) in [(back, 4), (back + 200, 5), (back + 600, 6)] {
        o.sent_by(now_ms, chunks);
    }
    // Then only the rest of that picture is passed over, and the gap is marked.
    let sent: Vec<_> = o.h.link.sent().into_iter().skip(3).collect();
    let marker = |chunk: &Vec<u8>| chunk.len() == TS_PACKET_LEN;
    let media: Vec<_> = sent.iter().filter(|chunk| !marker(chunk)).collect();
    assert_eq!(media, [&ts_chunk(1), &ts_chunk(3), &ts_chunk(4)]);
    assert!(marker(&sent[0]) && marker(&sent[2]));
    assert_eq!(o.h.ring.stats().skip_to_live, 0);
    assert!(o.h.shutdown(o.worker));
}

#[test]
fn an_outage_longer_than_the_window_costs_only_what_is_too_old() {
    for passthrough in [false, true] {
        // Given a receiver that is away while media of the outage leaves the 2 s window.
        let o = Outage::new();
        if passthrough {
            o.h.ring.follow_camera();
        }
        o.encode(1, 0);
        o.sent_by(0, 1);
        o.h.link.set_up(false);
        o.encode(2, 100);
        let missed = o.retry_after(100);
        o.clock.store(missed, Ordering::Relaxed);
        let back = o.retry_after(missed);
        o.encode(3, back - 1_500);
        o.clock.store(2_101, Ordering::Relaxed);
        assert!(wait_until(LIMIT, || o.h.ring.stats().dropped_unsent > 0));
        o.encode(4, back - 500);
        // When it is back.
        o.h.link.set_up(true);
        for (now_ms, chunks) in [(back, 2), (back + 600, 3)] {
            o.sent_by(now_ms, chunks);
        }
        // Then it gets all that is still fresh, with the gap marked once.
        let sent = o.h.link.sent().split_off(1);
        let sizes: Vec<_> = sent.iter().map(Vec::len).collect();
        assert_eq!(
            sizes,
            [TS_PACKET_LEN, PAYLOAD_FULL, PAYLOAD_FULL],
            "passthrough {passthrough}"
        );
        assert_eq!(sent[1..], [3, 4].map(ts_chunk));
        let stats = o.h.ring.stats();
        assert_eq!((stats.dropped_unsent, stats.skip_to_live), (1, 1));
        assert!(o.h.shutdown(o.worker));
    }
}

/// Two seconds of media around an outage, ten chunks a second, and when it ends.
fn two_seconds_around_an_outage() -> (Outage, u64) {
    let o = Outage::new();
    for chunk in 0..10 {
        o.encode(chunk, u64::from(chunk) * 100);
    }
    o.sent_by(900, 10);
    o.h.link.set_up(false);
    o.encode(10, 1_000);
    let back = o.retry_after(1_000);
    assert_eq!(back, 2_000);
    for chunk in 11..20 {
        o.encode(chunk, u64::from(chunk) * 100);
    }
    (o, back)
}

#[test]
fn a_long_round_trip_is_not_taken_for_a_queue() {
    // Given libsrt, which reports 100 ms until it has measured the round trip.
    let (o, back) = two_seconds_around_an_outage();
    *o.h.link.rtt_ms.lock() = 100.0;
    o.h.link.set_up(true);
    o.sent_by(back, 13);
    o.sent_by(back + 240, 16);
    // When 400 ms of media are on their way over a round trip of 300 ms.
    *o.h.link.rtt_ms.lock() = 300.0;
    o.h.link.set_snd_buf_pkts(5);
    o.sent_by(back + 240, 16);
    // Then the replay still catches up.
    assert_eq!(o.sent_by(back + 440, 19).len(), 19);
    o.h.reconnect_cancel.cancel();
    assert!(o.h.shutdown(o.worker));
}

#[test]
fn a_replay_runs_at_five_quarters_of_its_own_speed() {
    // Given two seconds of media around an outage.
    let (o, back) = two_seconds_around_an_outage();
    // When the receiver is back, then 250 ms go out at once and the rest when it is due.
    o.h.link.set_up(true);
    for (after_ms, repeated) in [(0, 3), (39, 3), (40, 4), (240, 6), (440, 9)] {
        let sent = o.sent_by(back + after_ms, 10 + repeated);
        assert_eq!(sent.len(), 10 + repeated, "{after_ms} ms after the return");
    }
    // When media queues up on the way, which also delays the answers, then it only
    // keeps pace until that has cleared.
    *o.h.link.rtt_ms.lock() = 600.0;
    o.h.link.set_snd_buf_pkts(5);
    o.sent_by(back + 440, 19);
    for (after_ms, queued, repeated) in [(839, 5, 12), (840, 5, 13), (840, 0, 13), (920, 0, 14)] {
        o.h.link.set_snd_buf_pkts(queued);
        let sent = o.sent_by(back + after_ms, 10 + repeated);
        assert_eq!(sent.len(), 10 + repeated, "{after_ms} ms after the return");
    }
    // And Stop does not wait for the rest.
    o.h.reconnect_cancel.cancel();
    let sent = o.sent_by(back + 920, 30).split_off(10);
    assert_eq!(sent, (0..20).map(ts_chunk).collect::<Vec<_>>());
    assert!(o.h.shutdown(o.worker));
}

#[test]
fn heartbeat_reports_skips_that_happened_before_subscription() {
    // Given a live session with a skip already committed before the client joins.
    gst::init().unwrap();
    let mut harness = Harness::new(false, None, None);
    harness.ring.push(&ts_chunk(1), 0);
    assert!(harness.ring.skip_to_live(2_001));
    let bus = harness.engine.bus.get().unwrap();
    let mut subscriber = bus.subscribe();
    Arc::get_mut(&mut harness.engine)
        .expect("unshared fixture")
        .origin = Instant::now().checked_sub(Duration::from_secs(3)).unwrap();
    // When the existing heartbeat publishes, then the late client gets the total.
    harness.engine.liveness_status_tick();
    let envelope = subscriber.try_recv().unwrap();
    let wire = serde_json::to_value(&envelope.params).unwrap();
    assert_eq!(wire["active_encode"]["skip_to_live"], 1);
}
