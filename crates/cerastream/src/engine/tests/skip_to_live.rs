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
fn a_replaced_connection_gets_what_was_encoded_during_the_break() {
    // Given a re-encoded stream that sent two pictures before the receiver went away.
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let clock = Arc::new(AtomicU64::new(0));
    let mut worker = h.worker();
    worker.ctx.clock = Some(clock.clone());
    let handle = thread::spawn(move || egress_loop(worker));
    let encode = |seed, now_ms| {
        clock.store(now_ms, Ordering::Relaxed);
        h.ring.push(&ts_chunk(seed), now_ms);
    };
    let limit = Duration::from_secs(5);
    let caught_up = || h.ring.stats().backlog_chunks == 0;
    encode(1, 0);
    encode(2, 0);
    encode(3, 1_000);
    assert!(wait_until(limit, caught_up));
    h.link.set_up(false);
    encode(4, 1_500);
    let retry_at = || {
        let inner = h.engine.inner.lock();
        inner.session.as_ref()?.reconnect.next_attempt_at_ms()
    };
    assert!(wait_until(limit, || retry_at().is_some()));
    // When it is back once the first picture has left the 2 s window.
    h.link.set_up(true);
    clock.store(retry_at().unwrap(), Ordering::Relaxed);
    assert!(wait_until(limit, caught_up));
    assert!(h.shutdown(handle));
    // Then only the rest of that picture is passed over, and the gap is marked.
    let sent: Vec<_> = h.link.sent().into_iter().skip(3).collect();
    let marker = |chunk: &Vec<u8>| chunk.len() == TS_PACKET_LEN;
    let media: Vec<_> = sent.iter().filter(|chunk| !marker(chunk)).collect();
    assert_eq!(media, [&ts_chunk(1), &ts_chunk(3), &ts_chunk(4)]);
    assert!(marker(&sent[0]) && marker(&sent[2]));
    assert_eq!(h.ring.stats().skip_to_live, 0);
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
