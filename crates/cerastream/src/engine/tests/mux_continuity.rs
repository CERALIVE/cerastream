use super::*;
use crate::engine::kept_link::{KeptLink, Link};
use crate::engine::mux_continuity::Accepted;

fn packet(cc: u8) -> [u8; TS_PACKET_LEN] {
    let mut p = [0xab; TS_PACKET_LEN];
    p[..4].copy_from_slice(&[0x47, 0, 65, 0x10 | cc]);
    p
}

fn next(accepted: &mut Accepted) -> u8 {
    let mut p = packet(1);
    accepted.handover().translate(&mut p);
    p[3] & 15
}

#[test]
fn a_missing_payload_stays_missing_on_either_side_of_the_bridge() {
    let mut history = Accepted::default();
    let mut fresh = history.handover();
    let mut original = [packet(8), packet(10)].concat();
    fresh.translate(&mut original);
    assert_eq!(original, [packet(8), packet(10)].concat());
    history.record(&original, original.len());

    let mut phase = history.handover();
    let mut head = packet(1);
    phase.translate(&mut head);
    assert_eq!(head, packet(11));
    history.record(&head, head.len());
    // Local 3 was lost before translation. Local 5 is lost after acceptance.
    let mut tail = [packet(2), packet(4), packet(5)].concat();
    phase.translate(&mut tail);
    let delivered = tail.as_chunks::<TS_PACKET_LEN>().0;
    assert_eq!(delivered, [packet(12), packet(14), packet(15)]);
    history.record(&tail, tail.len());
    // The receiver last saw 14. Handover must follow accepted 15, not
    // conceal its downstream loss by reusing 15.
    assert_eq!(next(&mut history), 0);
}

#[test]
fn adaptation_only_holds_wrap_and_marked_payload_stays_marked() {
    let mut history = Accepted::default();
    history.record(&packet(15), TS_PACKET_LEN);
    let mut marker = [0xff; TS_PACKET_LEN];
    marker[..6].copy_from_slice(&[0x47, 0, 65, 0x22, 183, 0x80]);
    let mut marked = packet(3);
    marked[3..6].copy_from_slice(&[0x33, 1, 0x80]);
    let mut null = packet(7);
    null[1..3].copy_from_slice(&[31, 255]);
    let mut bytes = [marker, null, marked, packet(4)].concat();
    history.handover().translate(&mut bytes);
    marker[3] = 0x2f;
    marked[3] = 0x30;
    assert_eq!(bytes, [marker, null, marked, packet(1)].concat());
}

#[test]
fn a_whole_counter_cycle_lost_at_handover_still_marks_the_wire() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = h.worker();
    assert_eq!(worker.send_ring_chunk(&packet(0)), EgressOutcome::Sent);
    for cc in 1..=16 {
        h.ring.push(&packet(cc & 15), 0);
    }
    assert!(h.ring.skip_to_live(10_000));
    assert_eq!(h.ring.stats().dropped_unsent, 16);
    let link = KeptLink::default();
    {
        let mut inner = h.engine.inner.lock();
        link.keep(Link::of(inner.session.as_ref().unwrap()));
        let mut new = Session::fake(Arc::new(LinkTransport::new(false)));
        assert!(link.hand_over(&mut new));
        inner.session = Some(new);
    }
    let worker = h.worker();
    let ring = worker.handles.ring.clone();
    let stop = worker.handles.stop.clone();
    ring.push(&packet(1), worker.ctx.now_ms());
    let handle = thread::spawn(move || egress_loop(worker));
    let done = wait_until(Duration::from_secs(3), || ring.stats().backlog_chunks == 0);
    stop.store(true, Ordering::Release);
    ring.close();
    handle.join().unwrap();
    assert!(done);
    let sent = h.link.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], packet(0));
    assert_eq!(&sent[1][..6], &[0x47, 0, 65, 0x20, 183, 0x80]);
    assert_eq!(sent[2], packet(1));
}

#[test]
fn failed_offer_and_short_write_only_commit_complete_accepted_packets() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = h.worker();
    let accepted = &worker.handles.accepted;
    h.link.full_before_send.store(1, Ordering::Release);
    assert_eq!(worker.send_ring_chunk(&packet(9)), EgressOutcome::Sent);
    h.link.set_up(false);
    assert_eq!(worker.send_ring_chunk(&packet(10)), EgressOutcome::Failed);
    assert_eq!(next(&mut accepted.lock()), 10);
    h.link.set_up(true);
    let mut split = packet(11);
    split[13..17].copy_from_slice(&[0x47, 0, 65, 0x1f]);
    let bytes = [packet(10), split].concat();
    let prefix = TS_PACKET_LEN + 13;
    *h.link.next_acceptance.lock() = Some(prefix);
    assert_eq!(
        worker.send_ring_chunk(&bytes),
        EgressOutcome::Partial(prefix)
    );
    assert_eq!(next(&mut accepted.lock()), 11);
    assert_eq!(
        h.link.sent().concat(),
        [&packet(9)[..], &bytes[..prefix]].concat()
    );
}

#[test]
fn retry_completes_a_split_packet_once_and_replacement_forgets_it() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = h.worker();
    let mut payload = packet(14);
    payload[9..13].copy_from_slice(&[0x47, 0, 65, 0x12]);
    *h.link.next_acceptance.lock() = Some(9);
    assert_eq!(worker.send_ring_chunk(&payload), EgressOutcome::Partial(9));
    assert_eq!(worker.send_ring_chunk(&payload[9..]), EgressOutcome::Sent);
    assert_eq!(h.link.sent().concat(), payload);
    assert_eq!(next(&mut worker.handles.accepted.lock()), 15);
    worker.rewind_after_replacement();
    assert_eq!(next(&mut worker.handles.accepted.lock()), 1);
    let fresh = Harness::new(true, None, None).worker();
    assert_eq!(next(&mut fresh.handles.accepted.lock()), 1);
}

#[test]
fn disk_replay_commits_only_accepted_media_not_the_marker() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_owned(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    let worker = h.worker();
    assert_eq!(worker.send_ring_chunk(&packet(4)), EgressOutcome::Sent);
    spool.set_engaged(true);
    spool.write_chunk(&packet(12)).unwrap();
    let drain = || {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.draining = true;
        session.drain_first_packet = true;
        drop(inner);
        h.engine.drain_tick();
    };
    let mut marker = true;
    *h.link.on_send.lock() = Some(Box::new(move || std::mem::take(&mut marker)));
    drain();
    assert_eq!(&h.link.sent()[1][..6], &[0x47, 0, 65, 0x2b, 183, 0x80]);
    assert_eq!(next(&mut worker.handles.accepted.lock()), 5);
    assert_eq!(h.liveness.count(), 1);
    *h.link.on_send.lock() = None;
    drain();
    assert_eq!(h.link.sent().last().unwrap(), &packet(12));
    assert_eq!(next(&mut worker.handles.accepted.lock()), 13);
    assert_eq!(h.liveness.count(), 2);
}

// Inject a deterministic playing base and a nonzero segment base on a
// late-requested pad. Observe the downstream segment, not private state.
fn mapped_time(h: &Harness, seconds: u64) -> gst::ClockTime {
    let handles = h.worker().handles;
    let pipeline = gst::Pipeline::new();
    let mux = gst::ElementFactory::make("mpegtsmux")
        .name("mux")
        .build()
        .unwrap();
    pipeline.add(&mux).unwrap();
    pipeline
        .set_clock(Some(&gst::SystemClock::obtain()))
        .unwrap();
    pipeline.set_base_time(gst::ClockTime::from_seconds(seconds));
    handles.timeline.install(&pipeline).unwrap();
    let pad = mux.request_pad_simple("sink_%d").unwrap();
    pad.set_active(true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let gst::EventView::Segment(s) = info.event().unwrap().view() {
            tx.send(
                s.segment()
                    .downcast_ref::<gst::ClockTime>()
                    .unwrap()
                    .base()
                    .unwrap(),
            )
            .unwrap();
        }
        gst::PadProbeReturn::Handled
    })
    .unwrap();
    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_base(gst::ClockTime::from_seconds(1));
    assert!(pad.send_event(gst::event::Segment::new(&segment)));
    let mapped = rx.try_recv().unwrap();
    assert_eq!(
        pipeline.base_time(),
        Some(gst::ClockTime::from_seconds(seconds))
    );
    if mapped > gst::ClockTime::SECOND {
        let age = mapped.checked_sub(gst::ClockTime::SECOND).unwrap();
        assert_eq!(
            mux.base_time(),
            pipeline.base_time().unwrap().checked_sub(age)
        );
    }
    pad.set_active(false).unwrap();
    mapped
}

#[test]
fn rollback_inherits_the_trial_output_but_a_new_destination_does_not() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let send = |cc| assert_eq!(h.worker().send_ring_chunk(&packet(cc)), EgressOutcome::Sent);
    let rebuild = |port_change| {
        let mut inner = h.engine.inner.lock();
        let kept = KeptLink::default();
        kept.keep(Link::of(inner.session.as_ref().unwrap()));
        let mut new = Session::fake(Arc::new(LinkTransport::new(false)));
        if port_change {
            new.transport_cfg.port += 1;
        }
        assert_eq!(kept.hand_over(&mut new), !port_change);
        let cc = next(&mut new.egress.accepted.lock());
        inner.session = Some(new);
        cc
    };
    assert_eq!(mapped_time(&h, 10), gst::ClockTime::from_seconds(1));
    send(13);
    assert_eq!(rebuild(false), 14);
    assert_eq!(mapped_time(&h, 13), gst::ClockTime::from_seconds(4));
    send(14);
    send(15);
    assert_eq!(rebuild(false), 0);
    assert_eq!(mapped_time(&h, 21), gst::ClockTime::from_seconds(12));
    send(0);
    send(1);
    assert_eq!(rebuild(true), 1);
    assert_eq!(mapped_time(&h, 25), gst::ClockTime::from_seconds(1));
    assert_eq!(
        h.link.sent(),
        [packet(13), packet(14), packet(15), packet(0), packet(1)]
    );
}

#[test]
fn early_audio_follows_the_opening_tables_without_waiting_for_another_group() {
    let mut history = Accepted::default();
    history.record(&packet(10), TS_PACKET_LEN);
    let mut pat = packet(1);
    pat[1..3].copy_from_slice(&[0x40, 0]);
    let mut pmt = pat;
    pmt[2] = 32;
    let mut audio = packet(1);
    audio[2] = 66;
    let mut next_audio = audio;
    next_audio[3] += 1;
    let mut group = [audio, next_audio, pat, pmt, packet(1)].concat();
    let mut phase = history.handover();
    phase.translate(&mut group);
    assert_eq!(group, [pat, pmt, audio, next_audio, packet(11)].concat());
    let mut later = [audio, pat, pmt].concat();
    phase.translate(&mut later);
    assert_eq!(later, [audio, pat, pmt].concat());
}
