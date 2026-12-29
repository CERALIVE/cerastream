use super::*;
use crate::engine::egress::drain_spool;
use crate::engine::kept_link::{KeptLink, Link};

fn packet(cc: u8) -> Vec<u8> {
    ts_chunk(cc)[..TS_PACKET_LEN].to_vec()
}

fn marker(previous: u8) -> Vec<u8> {
    let mut bytes = vec![0xff; TS_PACKET_LEN];
    bytes[..6].copy_from_slice(&[0x47, 0, 0x21, 0x20 | previous, 183, 0x80]);
    bytes
}

fn transfer(h: &Harness) {
    let mut inner = h.engine.inner.lock();
    let kept = KeptLink::default();
    kept.keep(Link::of(inner.session.as_ref().unwrap()));
    let mut new = Session::fake(Arc::new(LinkTransport::new(false)));
    assert!(kept.hand_over(&mut new));
    inner.session = Some(new);
}

fn drain(h: &Harness) {
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.draining = true;
        session.drain_first_packet = true;
    }
    h.engine.drain_tick();
}

// The last accepted payload was 0. The next two counters would look
// continuous even after losing a whole cycle. Inspect the actual marker.
fn next_live(h: &Harness, gap: bool) {
    let from = h.link.sent_len();
    let worker = h.worker();
    let ring = worker.handles.ring.clone();
    let stop = worker.handles.stop.clone();
    for cc in [1, 2] {
        ring.push(&packet(cc), worker.ctx.now_ms());
    }
    let handle = thread::spawn(move || egress_loop(worker));
    let done = wait_until(Duration::from_secs(3), || ring.stats().backlog_chunks == 0);
    stop.store(true, Ordering::Release);
    ring.close();
    handle.join().unwrap();
    assert!(done);
    let sent = h.link.sent();
    let mut expected = Vec::new();
    if gap {
        expected.push(marker(0));
    }
    expected.extend([packet(1), packet(2)]);
    let headers = |writes: &[Vec<u8>]| writes.iter().map(|p| p[..6].to_vec()).collect::<Vec<_>>();
    eprintln!("gap={gap} actual={:02x?}", headers(&sent[from..]));
    assert_eq!(headers(&sent[from..]), headers(&expected));
    assert_eq!(&sent[from..], expected);
}

#[test]
fn drained_active_segment_does_not_announce_another_gap() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 192));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.write_chunk(&packet(15)).unwrap();
    drain(&h);
    assert!(!spool.is_engaged());
    assert_eq!(spool.spooled_bytes(), 192);
    assert_eq!(h.worker().send_ring_chunk(&packet(0)), EgressOutcome::Sent);
    assert_eq!(h.link.sent(), [marker(14), packet(15), packet(0)]);
    transfer(&h);
    next_live(&h, false);
}

// Lose a full CC cycle after the first replay marker. Even an apparently
// continuous payload sequence needs a second announcement at the loss.
fn truncated_replay(handover: bool) {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 4096));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.write_chunk(&packet(0)).unwrap();
    let lost: Vec<_> = (1..=16).flat_map(|cc| packet(cc & 15)).collect();
    spool.write_chunk(&lost).unwrap();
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
        .set_len(4 + TS_PACKET_LEN as u64 + 2)
        .unwrap();
    drain(&h);
    assert_eq!(h.link.sent(), [marker(15), packet(0)]);
    assert!(!segment.exists());
    assert!(!spool.is_engaged());
    assert_eq!(spool.spooled_bytes(), 0);
    if handover {
        transfer(&h);
    }
    next_live(&h, true);
    assert!(!spool.gap_at_handover());
}

#[test]
fn truncated_replay_marks_live_once() {
    truncated_replay(false);
}

#[test]
fn truncated_replay_marks_retained_handover_once() {
    truncated_replay(true);
}

#[test]
fn unpublished_preroll_only_passes_on_an_inherited_gap() {
    for inherited in [false, true] {
        let ring = CatchUpRing::new(2000, 3 * TS_PACKET_LEN as u64);
        if inherited {
            ring.inherit_gap();
        }
        for cc in 0..5 {
            ring.push(&packet(cc), 0);
        }
        assert!(ring.stats().dropped_unsent > 0);
        ring.discard_preroll();
        ring.push(&packet(5), 1);
        assert_eq!(ring.stats().backlog_chunks, 0);
        assert_eq!(ring.gap_at_handover(), inherited);
    }
}

#[test]
fn oversized_ram_drop_follows_the_older_backlog() {
    let ring = CatchUpRing::new(2000, 3 * TS_PACKET_LEN as u64);
    ring.push(&packet(0), 0);
    ring.push(&ts_chunk(1), 1);
    let mut bytes = Vec::new();
    let old = ring.next_unsent(&mut bytes, Duration::ZERO).unwrap();
    assert_eq!(bytes, packet(0));
    assert!(!old.discontinuous);
    ring.commit_sent(old.seq);
    assert!(ring.gap_at_handover());
    ring.push(&packet(8), 2);
    ring.push(&packet(9), 3);
    for (cc, gap) in [(8, true), (9, false)] {
        let pending = ring.next_unsent(&mut bytes, Duration::ZERO).unwrap();
        assert_eq!(bytes, packet(cc));
        assert_eq!(pending.discontinuous, gap);
        ring.commit_sent(pending.seq);
    }
    assert!(!ring.gap_at_handover());
}

#[test]
fn unread_and_retry_only_each_mark_the_next_graph_once() {
    gst::init().unwrap();
    for retry in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let spool = Arc::new(open_spool(dir.path().into(), 4096));
        let h = Harness::new(true, Some(spool.clone()), None);
        assert_eq!(h.worker().send_ring_chunk(&packet(0)), EgressOutcome::Sent);
        spool.set_engaged(true);
        if retry {
            spool.retry_front(packet(1));
            assert_eq!(spool.spooled_bytes(), 0);
        } else {
            spool.write_chunk(&packet(1)).unwrap();
            assert_eq!(spool.spooled_bytes(), 192);
        }
        eprintln!("retry_only={retry}");
        transfer(&h);
        next_live(&h, true);
    }
}

fn refused(ram: bool, handover: bool) {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 0));
    let h = Harness::new(true, Some(spool.clone()), None);
    let worker = h.worker();
    assert_eq!(worker.send_ring_chunk(&packet(0)), EgressOutcome::Sent);
    spool.set_engaged(true);
    let lost: Vec<_> = (1..=16).flat_map(|n| packet(n & 15)).collect();
    if ram {
        h.ring.push(&packet(1), 0);
        assert!(h.ring.skip_to_live(10_000));
        h.ring.push(&lost, 10_000);
        let pending = h.ring.next_unsent(&mut Vec::new(), Duration::ZERO).unwrap();
        assert!(pending.discontinuous);
        drain_spool(&worker, &mut Vec::new());
        assert_eq!(h.ring.stats().backlog_chunks, 0);
    } else {
        assert_eq!(worker.send_ring_chunk(&lost), EgressOutcome::Absorbed);
    }
    assert_eq!(spool.effective_budget(), 0);
    assert_eq!(spool.spooled_bytes(), 0);
    assert_eq!(h.link.sent(), [packet(0)]);
    eprintln!("RAM={ram} handover={handover} budget=0");
    if handover {
        transfer(&h);
    } else {
        drain(&h);
        assert!(!spool.is_engaged());
    }
    next_live(&h, true);
}

#[test]
fn zero_budget_direct_drop_survives_transfer() {
    refused(false, true);
}

#[test]
fn zero_budget_ram_drop_preserves_pending_gap_across_transfer() {
    refused(true, true);
}

#[test]
fn zero_budget_direct_drop_marks_next_live_media_once() {
    refused(false, false);
}

#[test]
fn zero_budget_ram_drop_marks_next_live_media_once() {
    refused(true, false);
}

#[test]
fn refused_suffix_after_live_prefix_marks_only_the_next_graph() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 0));
    let h = Harness::new(true, Some(spool.clone()), None);
    *h.link.next_acceptance.lock() = Some(TS_PACKET_LEN);
    let bytes: Vec<_> = (0..=16).flat_map(|n| packet(n & 15)).collect();
    assert_eq!(h.worker().send_ring_chunk(&bytes), EgressOutcome::Absorbed);
    assert!(spool.is_engaged());
    assert_eq!(spool.spooled_bytes(), 0);
    assert_eq!(h.link.sent(), [packet(0)]);
    transfer(&h);
    next_live(&h, true);
}

#[test]
fn older_retry_cannot_consume_a_refused_tail() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 0));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.retry_front(packet(0));
    assert_eq!(
        h.worker().send_ring_chunk(&packet(1)),
        EgressOutcome::Absorbed
    );
    h.link.set_up(false);
    drain(&h);
    assert!(spool.is_engaged());
    assert!(h.link.sent().is_empty());
    h.link.set_up(true);
    drain(&h);
    assert_eq!(h.link.sent(), [marker(15), packet(0)]);
    assert!(!spool.is_engaged());
    transfer(&h);
    next_live(&h, true);
}

#[test]
fn refusal_marks_only_the_next_stored_record_even_if_its_marker_fails() {
    for fail_marker in [false, true] {
        check_stored_gap(fail_marker);
    }
}

fn check_stored_gap(fail_marker: bool) {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().into(), 3 * 192));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    let worker = h.worker();
    let lost: Vec<_> = (0..16).flat_map(packet).collect();
    for bytes in [packet(14), packet(15), lost.clone(), lost, packet(0)] {
        assert_eq!(worker.send_ring_chunk(&bytes), EgressOutcome::Absorbed);
    }
    assert_eq!(spool.spooled_bytes(), 3 * 192);
    if fail_marker {
        // Fail only the first offer of the marker following the two older records.
        let mut calls = 0;
        *h.link.on_send.lock() = Some(Box::new(move || {
            calls += 1;
            calls != 4
        }));
        drain(&h);
        assert_eq!(h.link.sent(), [marker(13), packet(14), packet(15)]);
        assert!(spool.is_engaged());
        *h.link.on_send.lock() = None;
    }
    drain(&h);
    assert_eq!(
        h.link.sent(),
        [marker(13), packet(14), packet(15), marker(15), packet(0)]
    );
    assert!(!spool.is_engaged());
    transfer(&h);
    next_live(&h, false);
}
