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
fn a_resize_receipt_cannot_join_keyframe_halves_across_sockets() {
    let ring = CatchUpRing::new(2_000, 40 * PAYLOAD_FULL as u64);
    let frame: Vec<_> = (0..31)
        .map(|n| ring.push(&ts_chunk(n), u64::from(n)).unwrap())
        .collect();
    for &chunk in &frame[..25] {
        ring.commit_sent(chunk);
    }
    assert_eq!(ring.took(frame[0], frame[30]), None);
    // No additional IDR. Socket B only gets a suffix of this keyframe.
    ring.rewind(10);
    for &chunk in &frame[15..] {
        ring.commit_sent(chunk);
    }
    assert_eq!(ring.took(frame[15], frame[30]), Some(true));
    assert_eq!(ring.took(frame[0], frame[30]), Some(false));
    // A complete replay is proof on one socket again.
    ring.rewind(31);
    for &chunk in &frame {
        ring.commit_sent(chunk);
    }
    assert_eq!(ring.took(frame[0], frame[30]), Some(true));
}

#[test]
fn an_evicted_partial_write_cannot_become_a_whole_picture() {
    let ring = CatchUpRing::new(2000, 3 * PAYLOAD_FULL as u64);
    let first = ring.push(&ts_chunk(1), 0).unwrap();
    ring.commit_prefix(first, 188);
    ring.commit_sent(first);
    let last = ring.push(&ts_chunk(2), 3000).unwrap();
    ring.commit_sent(last);
    assert_eq!(ring.took(first, last), Some(false));
    assert_eq!(ring.took(last, last), Some(true));
}

#[test]
fn chunks_count_as_taken_only_whole_and_together() {
    let ring = CatchUpRing::new(2_000, 3 * PAYLOAD_FULL as u64);
    let queue = |n: u8| {
        ring.push(&ts_chunk(n), u64::from(n))
            .expect("the ring is open")
    };
    let (first, last) = (queue(1), queue(2));
    ring.commit_sent(first);
    assert_eq!(ring.took(first, last), None);
    ring.commit_sent(last);
    assert_eq!(ring.took(first, last), Some(true));
    // A replacement taking only the suffix cannot certify the whole picture.
    ring.rewind(1);
    assert_eq!(ring.took(first, last), Some(false));
    assert_eq!(ring.took(last, last), None);
    ring.commit_sent(last);
    assert_eq!(ring.took(first, last), Some(false));
    assert_eq!(ring.took(last, last), Some(true));
    ring.rewind(2);
    ring.commit_sent(first);
    assert_eq!(ring.took(first, last), None);
    ring.commit_sent(last);
    assert_eq!(ring.took(first, last), Some(true));

    let cut_short = queue(3);
    ring.commit_prefix(cut_short, 188);
    ring.commit_sent(cut_short);
    assert_eq!(ring.took(cut_short, cut_short), Some(false));
    let on_disk = queue(4);
    ring.commit_absorbed(on_disk);
    assert_eq!(ring.took(on_disk, on_disk), Some(false));
    let dropped = queue(5);
    assert_eq!(ring.took(dropped, dropped), None);
    let newest = [6, 7, 8].map(queue);
    assert_eq!(ring.took(dropped, dropped), Some(false));
    for chunk in newest {
        ring.commit_sent(chunk);
    }
    assert_eq!(ring.took(newest[0], newest[2]), Some(true));
    ring.rewind(0);
    assert_eq!(ring.took(newest[0], newest[2]), Some(false));
    ring.close();
    assert_eq!(ring.push(&ts_chunk(9), 9), None);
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
