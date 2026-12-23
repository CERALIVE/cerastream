use super::*;
use crate::engine::teardown::{drain_egress_ring, DrainOutcome};
use cerastream_transport::PAYLOAD_REDUCED;

const WAIT: Duration = Duration::from_secs(3);

fn silent_peer() -> (Harness, Arc<AtomicU64>, thread::JoinHandle<()>) {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    h.link.feedback_active.store(true, Ordering::Relaxed);
    h.link.feedback_step.store(0, Ordering::Relaxed);
    h.link.set_snd_buf_pkts(SND_BUF_ALARM_PKTS + 64);
    let clock = Arc::new(AtomicU64::new(0));
    let mut worker = h.worker();
    worker.ctx = h.engine.egress_ctx();
    worker.ctx.clock = Some(clock.clone());
    let handle = thread::spawn(move || egress_loop(worker));
    assert!(wait_until(WAIT, || h.down.load(Ordering::Acquire)));
    (h, clock, handle)
}

fn check_cut(now: u64) {
    let (mut h, clock, handle) = silent_peer();
    let handles = h.worker().handles;
    let reads = || h.link.stats_reads.load(Ordering::Relaxed);
    let initial = reads();
    // Let a paused worker anchor its first retry before advancing the clock.
    assert!(wait_until(WAIT, || reads() > initial
        || h.engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .reconnect
            .is_active()));
    clock.store(now, Ordering::Relaxed);
    h.ring.push(&ts_chunk(1), now);
    let before = reads();
    let delivered = wait_until(WAIT, || {
        h.ring.stats().backlog_chunks == 0 && reads() >= before + 3
    });
    assert_eq!((h.link.stops(), h.link.starts()), (0, 0));
    assert!(
        delivered,
        "worker stopped sending or polling the silent peer"
    );
    assert_eq!(h.link.sent(), [ts_chunk(1)]);
    assert!(h.down.load(Ordering::Acquire));
    assert!(!h.reconnect_request.load(Ordering::Acquire));
    assert_eq!(
        drain_egress_ring(&handles, Duration::ZERO),
        DrainOutcome::TimedOut
    );
    h.link.feedback_step.store(1, Ordering::Relaxed);
    assert!(wait_until(WAIT, || !h.down.load(Ordering::Acquire)
        && !handles.reconnect_in_flight.load(Ordering::Acquire)));
    assert!(h.drain_events().is_empty());
    h.ring.push(&ts_chunk(2), now);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    assert!(h.shutdown(handle));
    assert!(matches!(
        h.drain_events().as_slice(),
        [Event::Status {
            streaming: true,
            ..
        }]
    ));
    assert_eq!(h.link.sent(), [ts_chunk(1), ts_chunk(2)]);
    assert_eq!((h.link.stops(), h.link.starts()), (0, 0));
}

#[test]
fn a_peer_that_answers_ends_the_doubt_without_waiting_for_a_deadline() {
    check_cut(0);
}

#[test]
fn a_two_second_cut_keeps_the_socket_that_answers_when_the_link_returns() {
    check_cut(2_000);
}

#[tokio::test]
async fn ordinary_stop_drains_a_queued_tail_in_doubt() {
    let (h, _, handle) = silent_peer();
    let (release, held) = std::sync::mpsc::channel();
    let mut first = true;
    *h.link.on_send.lock() = Some(Box::new(move || {
        if std::mem::take(&mut first) {
            held.recv_timeout(WAIT).unwrap();
        }
        true
    }));
    h.ring.push(&ts_chunk(1), 0);
    h.ring.push(&ts_chunk(2), 0);
    let handles = h.worker().handles;
    h.engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .egress_thread = Some(handle);
    let ring = h.ring.clone();
    let link = h.link.clone();
    *handles.ring_drain_checkpoint.lock() = Some(Box::new(move || {
        assert_eq!(ring.stats().backlog_chunks, 2);
        link.set_snd_buf_pkts(0);
        release.send(()).unwrap();
    }));
    let stopped = tokio::time::timeout(WAIT, h.engine.stop_impl(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.state, StreamState::Idle);
    assert!(h.finished.load(Ordering::Acquire));
    assert_eq!(h.link.sent(), [ts_chunk(1), ts_chunk(2)]);
    assert_eq!((h.link.stops(), h.link.starts()), (1, 0));
}

fn first_retry_scheduled(h: &Harness) -> bool {
    let inner = h.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    session.reconnect.next_attempt_at_ms() == Some(1_000)
}

#[test]
fn broken_socket_in_doubt_redials_once_and_rewinds() {
    let (h, clock, handle) = silent_peer();
    let mut first = ts_chunk(1);
    first[3..6].copy_from_slice(&[0x31, 1, 0]);
    h.ring.push(&first, 0);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    h.link.set_up(false);
    h.ring.push(&ts_chunk(2), 0);
    assert!(wait_until(WAIT, || first_retry_scheduled(&h)));
    h.link.set_up(true);
    h.link.set_snd_buf_pkts(0);
    clock.store(1_000, Ordering::Relaxed);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    assert!(h.shutdown(handle));
    let mut replay = first.clone();
    replay[5] = TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent(), [first, replay, ts_chunk(2)]);
    assert_eq!((h.link.stops(), h.link.starts()), (1, 1));
}

fn fill_before_each_acceptance(h: &Harness) {
    let link = Arc::downgrade(&h.link);
    h.link.full_before_send.store(3, Ordering::Relaxed);
    *h.link.on_send.lock() = Some(Box::new(move || {
        link.upgrade()
            .unwrap()
            .full_before_send
            .store(3, Ordering::Relaxed);
        true
    }));
}

#[test]
fn full_buffer_retries_only_the_unaccepted_marker_or_part() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let mut worker = h.worker();
    worker.payload_size = PAYLOAD_REDUCED;
    fill_before_each_acceptance(&h);
    let chunk = ts_chunk(1);
    h.ring.push(&chunk, 0);
    let pending = h.ring.next_unsent(&mut Vec::new(), Duration::ZERO).unwrap();
    h.ring.commit_sent(pending.seq);
    h.ring.rewind(1);
    // Ordinary Stop cancels redials before flushing the tail.
    h.reconnect_cancel.cancel();
    let handle = thread::spawn(move || egress_loop(worker));
    let delivered = wait_until(WAIT, || h.ring.stats().backlog_chunks == 0);
    assert!(h.shutdown(handle));
    assert!(delivered);
    let mut marker = vec![0xff; TS_PACKET_LEN];
    marker[..6].copy_from_slice(&[0x47, 0, 0x21, 0x20, 183, 0x80]);
    let (first, last) = chunk.split_at(PAYLOAD_REDUCED);
    assert_eq!(h.link.sent(), [marker, first.to_vec(), last.to_vec()]);
    assert_eq!(h.liveness.count(), 2);
    assert!(!h.reconnect_request.load(Ordering::Acquire));
    assert_eq!((h.link.stops(), h.link.starts()), (0, 0));
}

#[test]
fn synthetic_disk_timeouts_retry_the_marker_and_each_part_in_order() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_owned(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    fill_before_each_acceptance(&h);
    let chunks = [ts_chunk(1), ts_chunk(8)];
    spool.set_engaged(true);
    for chunk in &chunks {
        spool.write_chunk(chunk).unwrap();
    }
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.transport_cfg = TransportConfig::default().reduced_packet_size();
        session.transport_cfg.limit_send_wait = false;
        session.draining = true;
        session.drain_first_packet = true;
    }
    h.engine.drain_tick();
    let sent = h.link.sent();
    assert_eq!(&sent[0][..6], &[0x47, 0, 0x21, 0x20, 183, 0x80]);
    assert_eq!(sent[0].len(), TS_PACKET_LEN);
    let (a, b) = chunks[0].split_at(PAYLOAD_REDUCED);
    let (c, d) = chunks[1].split_at(PAYLOAD_REDUCED);
    assert_eq!(&sent[1..], [a, b, c, d]);
    assert!(!spool.is_engaged());
    assert_eq!(h.liveness.count(), 4);
    assert!(!h.reconnect_request.load(Ordering::Acquire));
    assert_eq!((h.link.stops(), h.link.starts()), (0, 0));
}

fn fail_after_prefix_and_timeout(h: &Harness) {
    let link = Arc::downgrade(&h.link);
    *h.link.on_send.lock() = Some(Box::new(move || {
        let link = link.upgrade().unwrap();
        link.full_before_send.store(1, Ordering::Relaxed);
        link.set_up(false);
        true
    }));
}

#[test]
fn full_then_broken_reports_the_accepted_prefix() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let mut worker = h.worker();
    worker.payload_size = PAYLOAD_REDUCED;
    fail_after_prefix_and_timeout(&h);
    let chunk = ts_chunk(2);
    assert_eq!(
        worker.send_ring_chunk(&chunk),
        EgressOutcome::Partial(PAYLOAD_REDUCED)
    );
    assert_eq!(h.link.sent(), [&chunk[..PAYLOAD_REDUCED]]);
    assert_eq!(h.link.full_before_send.load(Ordering::Relaxed), 0);
    assert_eq!(h.liveness.count(), 1);
    assert!(h.reconnect_request.load(Ordering::Acquire));
}

#[test]
fn full_then_broken_redials_and_replays_only_the_suffix() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let clock = Arc::new(AtomicU64::new(0));
    let mut worker = h.worker();
    worker.ctx.clock = Some(clock.clone());
    worker.payload_size = PAYLOAD_REDUCED;
    fail_after_prefix_and_timeout(&h);
    let chunk = ts_chunk(2);
    h.ring.push(&chunk, 0);
    let handle = thread::spawn(move || egress_loop(worker));
    assert!(wait_until(WAIT, || first_retry_scheduled(&h)));
    assert_eq!(h.link.full_before_send.load(Ordering::Relaxed), 0);
    assert_eq!(h.ring.stats().bytes, TS_PACKET_LEN as u64);
    assert_eq!(h.liveness.count(), 1);
    *h.link.on_send.lock() = None;
    h.link.set_up(true);
    clock.store(1_000, Ordering::Relaxed);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    assert!(h.shutdown(handle));
    let sent = h.link.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], chunk[..PAYLOAD_REDUCED]);
    assert_eq!(&sent[1][..6], &[0x47, 0, 0x21, 0x27, 183, 0x80]);
    assert_eq!(sent[1].len(), TS_PACKET_LEN);
    assert_eq!(sent[2], chunk[PAYLOAD_REDUCED..]);
    assert_eq!(h.liveness.count(), 2);
    assert_eq!((h.link.stops(), h.link.starts()), (1, 1));
}

#[test]
fn stop_ends_full_buffer_wait() {
    check_interrupted_wait(false);
}

#[test]
fn sends_closed_ends_full_buffer_wait() {
    check_interrupted_wait(true);
}

fn check_interrupted_wait(retire: bool) {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let handles = h.worker().handles;
    h.link.full_before_send.store(usize::MAX, Ordering::Relaxed);
    h.ring.push(&ts_chunk(1), 0);
    let handle = h.spawn_worker();
    assert!(wait_until(WAIT, || h
        .link
        .full_before_send
        .load(Ordering::Relaxed)
        <= usize::MAX - 3));
    if retire {
        handles.sends_closed.store(true, Ordering::Release);
    } else {
        h.stop.store(true, Ordering::Release);
    }
    assert!(join_bounded(handle, &h.finished, WAIT));
    assert!(h.link.sent().is_empty());
    assert_eq!(h.liveness.count(), 0);
    assert!(!h.reconnect_request.load(Ordering::Acquire));
    assert!(!h.down.load(Ordering::Acquire));
    assert_eq!((h.link.stops(), h.link.starts()), (0, 0));
}

#[test]
fn only_sessions_without_disk_limit_the_send_wait() {
    let params = crate::engine::srt_ingest_standby_tests::params("generic_test_pattern");
    for enabled in [false, true] {
        let mut cfg = Config::default();
        cfg.spool.enabled = enabled;
        let engine = Engine::new(cfg, HardwareKind::Generic);
        assert_eq!(engine.transport_config(&params).limit_send_wait, !enabled);
    }
}
