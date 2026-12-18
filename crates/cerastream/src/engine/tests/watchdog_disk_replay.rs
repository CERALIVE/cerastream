use super::watchdog_reconnect::Manager;
use super::*;
use crate::engine::buffering::drain_step;
use crate::engine::egress::drain_spool;
use cerastream_transport::reconnect::ReconnectOutcome;

fn reconnect(h: &Harness, now: u64) {
    let ctx = h.engine.egress_ctx();
    assert!(h.reconnect_request.load(Ordering::Acquire));
    assert!(ctx
        .reconnect_step(&h.reconnect_cancel, &mut None, || now)
        .is_none());
    assert!(matches!(
        ctx.reconnect_step(&h.reconnect_cancel, &mut None, || now + 1_000),
        Some(crate::engine::transport::EgressReconnectOutcome::Finished(
            ReconnectOutcome::Reconnected { .. }
        ))
    ));
}

fn replay_chunk(seed: u8) -> Vec<u8> {
    let mut chunk = ts_chunk(seed);
    for packet in chunk.as_chunks_mut::<TS_PACKET_LEN>().0 {
        packet[3] |= 0x20;
        packet[4..6].copy_from_slice(&[1, 0]);
    }
    chunk
}

#[test]
fn sliced_retry_marks_unread_eviction_after_the_retry_send() {
    check_sliced_eviction(true, true);
}

#[test]
fn sliced_retry_retires_a_consumed_segment_without_a_gap() {
    check_sliced_eviction(true, false);
}

#[test]
fn sliced_regular_replay_marks_unread_eviction_after_a_split_record() {
    check_sliced_eviction(false, true);
}

#[test]
fn sliced_regular_replay_retires_a_consumed_segment_without_a_gap() {
    check_sliced_eviction(false, false);
}

fn check_sliced_eviction(retry: bool, unread: bool) {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let budget = if unread { 2640 } else { 1320 };
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), budget));
    let h = Harness::new(true, Some(spool.clone()), None);
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.transport_cfg = TransportConfig::default().reduced_packet_size();
    }
    let mut worker = h.worker();
    let clock = Arc::new(AtomicU64::new(0));
    worker.ctx.clock = Some(clock.clone());
    let head = ts_chunk(0);
    spool.set_engaged(true);
    spool.write_chunk(&head).unwrap();
    if unread {
        spool.write_chunk(&ts_chunk(7)).unwrap();
    }
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    let mut buf = Vec::new();
    if retry {
        let mut calls = 0;
        *h.link.on_send.lock() = Some(Box::new(move || {
            calls += 1;
            calls <= 2 // Accept the marker and six packets, then fail CC 6.
        }));
        drain_spool(&worker, &mut buf);
        assert!(spool.is_engaged());
        reconnect(&h, 2_000);
    }

    // The final send of A succeeds but exhausts this slice. Only the
    // worker's next RAM handoff can move the new chunk to disk.
    let survivor = ts_chunk(if unread { 14 } else { 7 });
    let incoming = survivor.clone();
    let ring = h.ring.clone();
    let last_send = if retry { 2 } else { 3 };
    let mut calls = 0;
    *h.link.on_send.lock() = Some(Box::new(move || {
        calls += 1;
        if calls == last_send {
            ring.push(&incoming, 51);
            clock.store(51, Ordering::Relaxed);
        }
        true
    }));
    drain_spool(&worker, &mut buf);
    assert!(!spool.is_engaged());
    assert_eq!(h.ring.stats().backlog_chunks, 0);
    assert_eq!(h.liveness.count(), 4);
    let sent = h.link.sent();
    let mut expected = vec![marker(15), head[..1128].to_vec()];
    if retry {
        expected.push(marker(5));
    }
    expected.push(head[1128..].to_vec());
    if unread {
        expected.push(marker(13));
    }
    expected.extend([survivor[..1128].to_vec(), survivor[1128..].to_vec()]);
    assert_eq!(sent.len(), expected.len());
    assert_eq!(sent, expected);
}

fn marker(cc: u8) -> Vec<u8> {
    let mut packet = vec![0xff; TS_PACKET_LEN];
    packet[..6].copy_from_slice(&[0x47, 0, 0x21, 0x20 | cc, 183, 0x80]);
    packet
}

#[test]
fn replacement_rewind_keeps_earlier_records_and_only_the_split_suffix() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = EgressWorker {
        payload_size: cerastream_transport::PAYLOAD_REDUCED,
        ..h.worker()
    };
    let mut buf = Vec::new();
    h.ring.push(&ts_chunk(0), 0);
    h.ring.commit_absorbed(0);
    let earlier = [ts_chunk(7), ts_chunk(14), ts_chunk(21)];
    for chunk in &earlier {
        h.ring.push(chunk, 0);
        let pending = h.ring.next_unsent(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(worker.send_ring_chunk(&buf), EgressOutcome::Sent);
        h.ring.commit_sent(pending.seq);
    }
    let split = ts_chunk(28);
    h.ring.push(&split, 0);
    let pending = h.ring.next_unsent(&mut buf, Duration::ZERO).unwrap();
    let mut accept = true;
    *h.link.on_send.lock() = Some(Box::new(move || std::mem::take(&mut accept)));
    let EgressOutcome::Partial(sent) = worker.send_ring_chunk(&buf) else {
        panic!("the final TS packet must fail");
    };
    assert_eq!(sent, 1128);
    h.ring.commit_prefix(pending.seq, sent);
    *h.link.on_send.lock() = None;
    reconnect(&h, 0);
    worker.handles.snd_buf_pkts.store(3, Ordering::Relaxed);
    worker.rewind_after_replacement();
    assert_eq!(h.ring.stats().backlog_chunks, 4);
    for (i, chunk) in earlier.iter().enumerate() {
        let pending = h.ring.next_unsent(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(buf, *chunk);
        assert_eq!(pending.discontinuous, i == 0);
        h.ring.commit_sent(pending.seq);
    }
    let tail = h.ring.next_unsent(&mut buf, Duration::ZERO).unwrap();
    assert_eq!(buf, split[1128..]);
    assert!(tail.discontinuous, "the skipped prefix is a separate gap");
    h.ring.commit_sent(tail.seq);
    assert_eq!(h.ring.stats().backlog_chunks, 0);
}

fn replay_after_eviction(unread: bool) -> Vec<Vec<u8>> {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let budget = if unread { 2640 } else { 1320 };
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), budget));
    let h = Harness::new(true, Some(spool.clone()), None);
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.transport_cfg = TransportConfig::default().reduced_packet_size();
    }
    spool.set_engaged(true);
    spool.write_chunk(&ts_chunk(0)).unwrap();
    if unread {
        spool.write_chunk(&ts_chunk(7)).unwrap();
    }
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    let mut writes = 0;
    *h.link.on_send.lock() = Some(Box::new(move || {
        writes += 1;
        writes <= 2
    }));
    h.engine.drain_tick();
    assert_eq!(spool.spooled_bytes(), budget);
    assert!(spool.is_engaged());
    let survivor = ts_chunk(if unread { 14 } else { 7 });
    spool.write_chunk(&survivor).unwrap();
    assert_eq!(spool.spooled_bytes(), 1320);
    *h.link.on_send.lock() = None;
    reconnect(&h, 2_000);
    h.engine.drain_tick();
    assert!(!spool.is_engaged());
    let sent = h.link.sent();
    assert_eq!(&sent[2][..6], &[0x47, 0, 0x21, 0x25, 183, 0x80]);
    assert_eq!(sent[3], ts_chunk(0)[1128..]);
    assert_eq!(sent[sent.len() - 2..].concat(), survivor);
    sent
}

#[test]
fn disk_retry_absent_keeps_eviction_at_the_normal_drain_head() {
    let dir = tempfile::tempdir().unwrap();
    let spool = open_spool(dir.path().to_path_buf(), 1320);
    spool.set_engaged(true);
    spool.write_chunk(&ts_chunk(0)).unwrap();
    spool.write_chunk(&ts_chunk(7)).unwrap();
    assert_eq!(
        spool.drain_next().unwrap(),
        crate::spool::DrainStep::Chunk(ts_chunk(7), false)
    );
}

#[test]
fn disk_retry_marks_the_survivor_after_unread_eviction() {
    let sent = replay_after_eviction(true);
    assert_eq!(sent.len(), 7);
    assert_eq!(&sent[4][..6], &[0x47, 0, 0x21, 0x2d, 183, 0x80]);
}

#[test]
fn disk_retry_does_not_mark_the_survivor_after_consumed_eviction() {
    let sent = replay_after_eviction(false);
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[4], ts_chunk(7)[..1128]);
}

#[test]
fn disk_replay_marker_for_a_ram_gap_keeps_the_exact_disk_budget() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let budget = 2 * (PAYLOAD_FULL as u64 + 4);
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), budget));
    let h = Harness::new(true, Some(spool.clone()), None);
    let first = replay_chunk(1);
    let next = ts_chunk(12);
    spool.set_engaged(true);
    spool.write_chunk(&first).unwrap();
    h.ring.push(&ts_chunk(8), 0);
    assert!(h.ring.skip_to_live(10_000));
    h.ring.push(&next, 10_001);
    let handle = h.spawn_worker();
    let absorbed = wait_until(Duration::from_secs(3), || {
        h.ring.stats().backlog_chunks == 0
    });
    assert!(h.shutdown(handle));
    assert!(absorbed);
    assert_eq!(spool.spooled_bytes(), budget);
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    h.engine.drain_tick();
    let sent = h.link.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(&sent[1][..6], &[0x47, 0, 0x21, 0x2b, 183, 0x80]);
    assert_eq!(sent[2], next);
}

fn fail_last_packet_after_ram_rewind(h: &Harness, chunk: &[u8]) {
    let worker = EgressWorker {
        payload_size: cerastream_transport::PAYLOAD_REDUCED,
        ..h.worker()
    };
    h.ring.push(chunk, 0);
    h.ring.commit_sent(0);
    h.ring.rewind(1);
    let mut writes = 0;
    let stop = h.stop.clone();
    *h.link.on_send.lock() = Some(Box::new(move || {
        writes += 1;
        if writes == 3 {
            stop.store(true, Ordering::Release);
            return false;
        }
        true
    }));
    let handle = thread::spawn(move || egress_loop(worker));
    let finished = wait_until(Duration::from_secs(3), || {
        h.finished.load(Ordering::Acquire) || h.ring.stats().backlog_chunks == 0
    });
    h.stop.store(true, Ordering::Release);
    handle.join().unwrap();
    assert!(finished);
    *h.link.on_send.lock() = None;
    let sent = h.link.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].len(), TS_PACKET_LEN);
    assert_eq!(sent[1], chunk[..1128]);
}

#[test]
fn live_handoff_after_a_ram_marker_spools_only_the_last_packet() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let budget = TS_PACKET_LEN as u64 + 4;
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), budget));
    let h = Harness::new(true, Some(spool.clone()), None);
    let chunk = ts_chunk(10);
    fail_last_packet_after_ram_rewind(&h, &chunk);
    assert_eq!(spool.spooled_bytes(), budget);
    assert_eq!(h.ring.stats().backlog_chunks, 0);
    h.ring.rewind(1);
    assert_eq!(h.ring.stats().backlog_chunks, 0, "disk owns the tail");
    reconnect(&h, 0);
    h.engine.drain_tick();
    let sent = h.link.sent();
    assert_eq!(
        sent.iter().map(Vec::len).collect::<Vec<_>>(),
        [188, 1128, 188, 188]
    );
    assert_eq!(&sent[0][..6], &[0x47, 0, 0x21, 0x29, 183, 0x80]);
    assert_eq!(&sent[2][..6], &[0x47, 0, 0x21, 0x2f, 183, 0x80]);
    assert_eq!([sent[1].as_slice(), sent[3].as_slice()].concat(), chunk);
    assert!(!spool.is_engaged());
}

#[test]
fn ram_discontinuity_keeps_only_unsent_media_after_a_split_failure() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let chunk = ts_chunk(10);
    fail_last_packet_after_ram_rewind(&h, &chunk);
    assert_eq!(h.ring.stats().bytes, TS_PACKET_LEN as u64);
    let mut tail = Vec::new();
    let pending = h.ring.next_unsent(&mut tail, Duration::ZERO).unwrap();
    assert!(pending.discontinuous);
    assert_eq!(tail, chunk[1128..]);
}

#[test]
fn disk_replay_marker_does_not_consume_media_or_budget_on_retry() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = ts_chunk(0);
    let second = ts_chunk(7);
    let budget = 2 * (PAYLOAD_FULL as u64 + 4);
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), budget));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.write_chunk(&first).unwrap();
    spool.write_chunk(&second).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    h.link.set_up(false);
    h.engine.drain_tick();
    assert!(h.link.sent().is_empty());
    assert_eq!(h.liveness.count(), 0);
    h.link.set_up(true);
    reconnect(&h, 2_000);
    let mut accept = true;
    *h.link.on_send.lock() = Some(Box::new(move || std::mem::take(&mut accept)));
    h.engine.drain_tick();
    assert_eq!(spool.spooled_bytes(), budget);
    assert_eq!(h.link.sent()[0].len(), TS_PACKET_LEN);
    assert_eq!(h.liveness.count(), 0, "the marker alone is not media");
    *h.link.on_send.lock() = None;
    reconnect(&h, 4_000);
    h.engine.drain_tick();
    let sent = h.link.sent();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[0], sent[1], "one marker per connection");
    assert_eq!(&sent[1][..6], &[0x47, 0, 0x21, 0x2f, 183, 0x80]);
    assert_eq!(&sent[2..], &[first, second]);
    assert!(!spool.is_engaged());
}

#[test]
fn disk_replay_marker_and_reduced_payload_failure_preserve_exact_suffix() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.transport_cfg = TransportConfig::default().reduced_packet_size();
    }
    let chunk = ts_chunk(10);
    spool.set_engaged(true);
    spool.write_chunk(&chunk).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    let mut writes = 0;
    *h.link.on_send.lock() = Some(Box::new(move || {
        writes += 1;
        writes <= 2
    }));
    h.engine.drain_tick();
    assert!(spool.is_engaged());
    *h.link.on_send.lock() = None;
    reconnect(&h, 2_000);
    h.engine.drain_tick();
    let sent = h.link.sent();
    assert_eq!(
        sent.iter().map(Vec::len).collect::<Vec<_>>(),
        [188, 1128, 188, 188]
    );
    assert_eq!(&sent[0][..6], &[0x47, 0, 0x21, 0x29, 183, 0x80]);
    assert_eq!(&sent[2][..6], &[0x47, 0, 0x21, 0x2f, 183, 0x80]);
    assert_eq!([sent[1].as_slice(), sent[3].as_slice()].concat(), chunk);
}

#[test]
fn live_handoff_replays_only_the_failed_part_before_new_media() {
    // Like SrtHandle, a failure in a later part hides prior acceptance.
    struct ReducedLink(Arc<LinkTransport>);
    impl Transport for ReducedLink {
        fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
            self.0.start(cfg)
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            payload
                .chunks(cerastream_transport::PAYLOAD_REDUCED)
                .try_fold(0, |sent, part| Ok(sent + self.0.send(part)?))
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            self.0.stats()
        }
        fn stop(&self) {
            self.0.stop();
        }
    }

    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.transport = Arc::new(ReducedLink(h.link.clone()));
        session.transport_cfg = TransportConfig::default().reduced_packet_size();
    }
    let worker = EgressWorker {
        payload_size: cerastream_transport::PAYLOAD_REDUCED,
        ..h.worker()
    };
    let mut first = replay_chunk(1);
    let second = replay_chunk(8);
    let mut accept = true;
    *h.link.on_send.lock() = Some(Box::new(move || std::mem::take(&mut accept)));
    assert_eq!(worker.send_ring_chunk(&first), EgressOutcome::Absorbed);
    let split = TS_PACKET_LEN * 6;
    assert_eq!(h.link.sent().concat(), first[..split]);
    assert_eq!(worker.send_ring_chunk(&second), EgressOutcome::Absorbed);

    *h.link.on_send.lock() = None;
    reconnect(&h, 0);
    h.engine.drain_tick();
    first[split + 5] |= TS_DISCONTINUITY_BIT;
    let sent = h.link.sent().concat();
    assert_eq!(sent.len(), first.len() + second.len());
    assert_eq!(sent, [first, second].concat());
    assert!(!spool.is_engaged());
}

#[test]
fn live_handoff_spools_the_suffix_of_a_short_write() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    let chunk = replay_chunk(1);
    *h.link.next_acceptance.lock() = Some(TS_PACKET_LEN);
    assert_eq!(h.worker().send_ring_chunk(&chunk), EgressOutcome::Absorbed);
    assert_eq!(h.link.sent().concat(), chunk[..TS_PACKET_LEN]);
    assert_eq!(spool.read_chunk().unwrap().unwrap(), chunk[TS_PACKET_LEN..]);
    assert!(h.reconnect_request.load(Ordering::Acquire));
    assert_eq!(h.liveness.count(), 1);
}

#[test]
fn disk_replay_retries_failed_head_before_later_records() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    let mut first = replay_chunk(1);
    let second = replay_chunk(8);
    spool.write_chunk(&first).unwrap();
    spool.write_chunk(&second).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    h.link.set_up(false);
    h.engine.drain_tick();
    assert_eq!(h.liveness.count(), 0);
    assert!(spool.is_engaged());

    h.link.set_up(true);
    reconnect(&h, 2_000);
    h.engine.drain_tick();
    first[5] |= TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent_len(), 2);
    assert_eq!(h.link.sent(), [first, second]);
    assert!(!spool.is_engaged());
}

#[test]
fn disk_replay_resumes_at_first_unaccepted_reduced_payload() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    h.engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .transport_cfg = TransportConfig::default().reduced_packet_size();
    spool.set_engaged(true);
    let mut first = replay_chunk(1);
    spool.write_chunk(&first).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    let mut accept = true;
    *h.link.on_send.lock() = Some(Box::new(move || std::mem::take(&mut accept)));
    h.engine.drain_tick();
    let split = TS_PACKET_LEN * 6;
    assert_eq!(h.link.sent()[0].len(), split);
    assert_eq!(h.liveness.count(), 1);

    *h.link.on_send.lock() = None;
    let second = replay_chunk(8);
    spool.write_chunk(&second).unwrap();
    reconnect(&h, 2_000);
    h.engine.drain_tick();
    first[5] |= TS_DISCONTINUITY_BIT;
    first[split + 5] |= TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent().concat(), [first, second].concat());
    assert!(!spool.is_engaged());
}

#[test]
fn disk_replay_does_not_commit_a_short_write_as_a_whole_record() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    let mut chunk = replay_chunk(1);
    spool.set_engaged(true);
    spool.write_chunk(&chunk).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    *h.link.next_acceptance.lock() = Some(TS_PACKET_LEN);
    h.engine.drain_tick();
    assert!(spool.is_engaged());
    assert_eq!(h.liveness.count(), 1);

    reconnect(&h, 2_000);
    h.engine.drain_tick();
    chunk[5] |= TS_DISCONTINUITY_BIT;
    chunk[TS_PACKET_LEN + 5] |= TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent().concat(), chunk);
    assert!(!spool.is_engaged());
}

#[test]
fn disk_replay_read_error_retires_queue_before_next_outage() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.write_chunk(&replay_chunk(1)).unwrap();
    spool.write_chunk(&replay_chunk(8)).unwrap();
    let segment = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&segment)
        .unwrap()
        .set_len(4 + PAYLOAD_FULL as u64 + 2)
        .unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    h.engine.drain_tick();
    assert_eq!(h.link.sent_len(), 1);
    assert!(!spool.is_engaged());
    assert_eq!(spool.spooled_bytes(), 0);
    assert!(!segment.exists());

    let mut fresh = replay_chunk(15);
    spool.set_engaged(true);
    spool.write_chunk(&fresh).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 2_000);
    h.engine.drain_tick();
    fresh[5] |= TS_DISCONTINUITY_BIT;
    assert_eq!(&h.link.sent()[1..], &[fresh]);
    assert!(!spool.is_engaged());
}

#[test]
fn successful_disk_replay_keeps_watchdog_alive_but_a_stuck_write_expires() {
    gst::init().expect("host GStreamer initialization");
    let dir = tempfile::tempdir().expect("spool directory");
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(Arc::clone(&spool)), None);
    let manager = Arc::new(Manager::default());
    let mut ctx = h.engine.egress_ctx();
    ctx.clock = Some(Arc::clone(&manager.clock));

    // No ring data is sent during this test: only disk replay can supply health
    // after the pre-outage send and the reconnect's first-send handoff expire.
    h.ring.push(&ts_chunk(1), 0);
    assert_eq!(h.link.send(&ts_chunk(1)).unwrap(), PAYLOAD_FULL);
    h.liveness.record(0);
    manager.tick(&h.engine, 0);

    const RECOVERED_MS: u64 = 10_000;
    const ACCEPTED_CHUNKS: u8 = 46;
    const INTERVAL_MS: u64 = 2_000;
    for seed in 0..=ACCEPTED_CHUNKS {
        spool.write_chunk(&ts_chunk(seed)).expect("buffer to disk");
    }
    spool.set_engaged(true);
    h.reconnect_request.store(true, Ordering::Release);
    assert!(ctx
        .reconnect_step(&h.reconnect_cancel, &mut None, || RECOVERED_MS - 1_000)
        .is_none());
    assert!(matches!(
        ctx.reconnect_step(&h.reconnect_cancel, &mut None, || RECOVERED_MS),
        Some(crate::engine::transport::EgressReconnectOutcome::Finished(
            ReconnectOutcome::Reconnected { attempts: 1 }
        ))
    ));

    let (engine, ring, clock) = (
        Arc::clone(&h.engine),
        Arc::clone(&h.ring),
        Arc::clone(&manager),
    );
    let mut pending = 0;
    let mut marker = true;
    *h.link.on_send.lock() = Some(Box::new(move || {
        if std::mem::take(&mut marker) {
            return true;
        }
        let last = RECOVERED_MS + u64::from(pending) * INTERVAL_MS;
        if pending == ACCEPTED_CHUNKS {
            // The next native write has entered but will not accept bytes.
            for elapsed in [2_999, 3_000] {
                ring.push(&ts_chunk(7), last + elapsed);
                clock.tick(&engine, last + elapsed);
            }
            return false;
        }
        ring.push(&ts_chunk(7), last);
        clock.tick(&engine, last);
        pending += 1;
        clock.clock.store(last + INTERVAL_MS, Ordering::Relaxed);
        true
    }));
    assert!(!drain_step(&ctx, &h.stop, None, Some(&h.ring)));

    assert_eq!(h.link.sent_len(), usize::from(ACCEPTED_CHUNKS) + 2);
    assert_eq!(h.link.sent()[1].len(), TS_PACKET_LEN);
    assert_eq!(h.liveness.count(), u64::from(ACCEPTED_CHUNKS) + 1);
    assert!(
        spool.is_engaged(),
        "a failed replay is not a completed drain"
    );
    assert_eq!(
        *manager.received.lock(),
        [0, 30_000, 60_000, 90_000],
        "watchdog must receive pings while the disk spool catches up beyond 90 seconds"
    );
    let last_acceptance = RECOVERED_MS + u64::from(ACCEPTED_CHUNKS) * INTERVAL_MS;
    assert!(h.engine.watchdog_healthy_at(last_acceptance + 2_999));
    assert!(!h.engine.watchdog_healthy_at(last_acceptance + 3_000));
    assert_eq!(
        h.liveness.last_frame_ms(),
        last_acceptance,
        "stamp acceptance after send; a failed write must not refresh it"
    );
    // Replay was the only accepted media since the first handshake. It must
    // let a fresh retry episode protect the same session after the second loss.
    let failed_at = last_acceptance + 3_000;
    assert!(ctx
        .reconnect_step(&h.reconnect_cancel, &mut None, || failed_at)
        .is_none());
    assert!(h.engine.watchdog_healthy_at(failed_at));
}

#[test]
fn live_ceiling_edits_do_not_rewind_across_disk_handoff() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    let worker = h.worker();
    let mut first = replay_chunk(1);
    let second = replay_chunk(8);
    spool.set_engaged(true);
    spool.write_chunk(&first).unwrap();
    h.engine
        .set_bitrate_impl(&cerastream_ipc::messages::SetBitrateParams {
            max_bitrate: 12_000,
        })
        .unwrap();
    h.ring.push(&second, 0);
    h.reconnect_request.store(true, Ordering::Release);
    reconnect(&h, 0);
    let engine = Arc::clone(&h.engine);
    *h.link.on_send.lock() = Some(Box::new(move || {
        engine
            .set_bitrate_impl(&cerastream_ipc::messages::SetBitrateParams { max_bitrate: 4_000 })
            .unwrap();
        true
    }));
    drain_spool(&worker, &mut Vec::new());
    *h.link.on_send.lock() = None;
    first[5] |= TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent(), [first, second]);
    assert!(!spool.is_engaged());
    worker.rewind_after_replacement();
    assert_eq!(h.ring.stats().backlog_chunks, 0);
    assert_eq!(h.ring.rewind_bitrate_bps(), 4_000_000);
}

#[test]
fn lowering_the_ceiling_keeps_the_replacement_margin_for_earlier_media() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = h.worker();
    let set_max = |max_bitrate| {
        h.engine
            .set_bitrate_impl(&cerastream_ipc::messages::SetBitrateParams { max_bitrate })
            .unwrap();
    };
    set_max(12_000);
    // The socket accepted 1.8 s at the higher rate before the link failed.
    for i in 0..2_051 {
        h.ring.push(&ts_chunk(i as u8), i * 1_316 * 8 / 12_000);
        h.ring.commit_sent(i);
    }
    h.reconnect_request.store(true, Ordering::Release);
    set_max(4_000);

    reconnect(&h, 1_800);
    worker.rewind_after_replacement();
    assert_eq!(h.ring.stats().backlog_chunks, 2_051);
    let mut buf = Vec::new();
    for i in 0..2_051 {
        let pending = h.ring.next_unsent(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(pending.seq, i);
        assert_eq!(pending.discontinuous, i == 0);
        assert_eq!(worker.send_ring_chunk(&buf), EgressOutcome::Sent);
        h.ring.commit_sent(pending.seq);
    }
    assert_eq!(h.link.sent_len(), 2_051);
    assert_eq!(h.ring.stats().backlog_chunks, 0);
    h.ring.push(&ts_chunk(0), 4_000);
    assert_eq!(h.ring.rewind_bitrate_bps(), 4_000_000);
}
