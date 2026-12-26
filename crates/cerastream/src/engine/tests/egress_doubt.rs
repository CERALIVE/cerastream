use super::*;
use crate::engine::egress::Resume;
use crate::engine::teardown::{drain_egress_ring, DrainOutcome};
use cerastream_core::config::RelayProtocol;
use cerastream_transport::PAYLOAD_REDUCED;

const WAIT: Duration = Duration::from_secs(3);

fn count_requests(encoder: &gst::Element) -> Arc<AtomicUsize> {
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    encoder.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::EVENT_UPSTREAM,
        move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() {
                if let Ok(force) = gstreamer_video::UpstreamForceKeyUnitEvent::parse(event) {
                    assert!(force.all_headers);
                    observed.fetch_add(1, Ordering::Release);
                    return gst::PadProbeReturn::Handled;
                }
            }
            gst::PadProbeReturn::Ok
        },
    );
    requests
}

#[test]
fn recovery_keyframe_discards_repeats_for_one_encoder_interval() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let handles = h.worker().handles;
    let encoder = gst::ElementFactory::make("x264enc")
        .property("key-int-max", 45u32)
        .build()
        .unwrap();
    let requests = count_requests(&encoder);
    encoder.set_state(gst::State::Playing).unwrap();
    let mut tick = crate::engine::lifecycle::recovery_keyframes(&encoder, 30.0, &handles);
    for (ms, edge, expected) in [
        (0, false, 0),
        (100, true, 1),
        (240, true, 1),
        (1599, true, 1),
        (1600, false, 1),
        (1600, true, 2),
        (3100, false, 2),
    ] {
        if edge {
            handles.recovery_keyframe.store(true, Ordering::Release);
        }
        tick(Duration::from_millis(ms));
        assert_eq!(requests.load(Ordering::Acquire), expected, "at {ms} ms");
    }
    handles.recovery_keyframe.store(true, Ordering::Release);
    handles.sends_closed.store(true, Ordering::Release);
    tick(Duration::from_millis(3200));
    encoder.set_state(gst::State::Null).unwrap();
    assert_eq!(requests.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn recovery_keyframe_only_when_the_peer_answers_a_live_transcoder() {
    use cerastream_ipc::messages::BalancerAlgorithm;

    gst::init().unwrap();
    for (passthrough, stopping) in [(true, false), (false, true), (false, false)] {
        let h = Harness::new(true, None, None);
        h.link.feedback_active.store(true, Ordering::Relaxed);
        let requests = {
            let mut inner = h.engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            let encoder = session.encoder.take().unwrap();
            session.pipeline.add(&encoder).unwrap();
            let requests = count_requests(&encoder);
            session.pipeline.set_state(gst::State::Playing).unwrap();
            session.encoder = (!passthrough).then_some(encoder);
            // The receiver allows less than asked for, and only that decides.
            session.transport_cfg.latency_ms = 60_000;
            session.transport_cfg.latency_max_ms = Some(200);
            h.engine.spawn_threads(session, BalancerAlgorithm::Fixed);
            assert_eq!(session.bitrate_thread.is_none(), passthrough);
            requests
        };
        h.ring.push(&ts_chunk(1), 0);
        let handles = h.worker().handles;
        // Both threads advance feedback, but only egress publishes the sampled depth.
        for depth in [1, 2] {
            h.link.set_snd_buf_pkts(depth);
            assert!(wait_until(WAIT, || h.link.sent_len() == 1
                && handles.snd_buf_pkts.load(Ordering::Relaxed) == depth));
        }
        h.link.feedback_step.store(0, Ordering::Relaxed);
        h.link.set_snd_buf_pkts(SND_BUF_ALARM_PKTS + 64);
        assert!(wait_until(WAIT, || h.down.load(Ordering::Acquire)));
        h.ring.push(&ts_chunk(2), 0);
        assert!(wait_until(WAIT, || h.link.sent_len() == 2));
        assert_eq!(requests.load(Ordering::Acquire), 0);
        if stopping {
            h.reconnect_cancel.cancel();
        }
        h.link.feedback_step.store(1, Ordering::Relaxed);
        assert!(wait_until(WAIT, || !h.down.load(Ordering::Acquire)
            && !handles.reconnect_in_flight.load(Ordering::Acquire)));
        let expected = usize::from(!passthrough && !stopping);
        if !passthrough {
            let ticks = || h.link.bitrate_ticks.load(Ordering::Acquire);
            let after_answer = ticks();
            assert!(wait_until(WAIT, || ticks() >= after_answer + 2));
        }
        assert!(!handles.recovery_keyframe.load(Ordering::Acquire));
        let before_next_send = requests.load(Ordering::Acquire);
        h.link.set_snd_buf_pkts(0);
        h.ring.push(&ts_chunk(3), 0);
        assert!(wait_until(WAIT, || h.link.sent_len() == 3));
        h.engine.stop_impl(None).await.unwrap();
        assert_eq!(before_next_send, expected);
        assert_eq!(requests.load(Ordering::Acquire), expected);
    }
}

#[test]
fn cancelled_recovery_keyframe_is_consumed_without_dispatch() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let handles = h.worker().handles;
    let encoder = gst::ElementFactory::make("identity").build().unwrap();
    let requests = count_requests(&encoder);
    encoder.set_state(gst::State::Playing).unwrap();
    let mut tick = crate::engine::lifecycle::recovery_keyframes(&encoder, 30.0, &handles);
    handles.recovery_keyframe.store(true, Ordering::Release);
    handles.reconnect_cancel.cancel();
    tick(Duration::ZERO);
    encoder.set_state(gst::State::Null).unwrap();
    assert!(!handles.recovery_keyframe.load(Ordering::Acquire));
    assert_eq!(requests.load(Ordering::Acquire), 0);
}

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

fn answered_after(silence_ms: u64) -> (Harness, Arc<AtomicU64>, thread::JoinHandle<()>) {
    answered_with(silence_ms, 5.0, 0, 0)
}

/// The answer reports `lost` packets and leaves `in_flight` ones unconfirmed.
fn answered_with(
    silence_ms: u64,
    rtt_ms: f64,
    lost: i64,
    in_flight: i32,
) -> (Harness, Arc<AtomicU64>, thread::JoinHandle<()>) {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    h.link.feedback_active.store(true, Ordering::Relaxed);
    let clock = Arc::new(AtomicU64::new(3_000));
    let mut worker = h.worker();
    worker.latency_ms = 1_501;
    worker.ctx = h.engine.egress_ctx();
    worker.ctx.clock = Some(clock.clone());
    let handle = thread::spawn(move || egress_loop(worker));
    assert!(wait_until(WAIT, || {
        h.link.feedback_counter.load(Ordering::Relaxed) >= 2
    }));
    h.link.feedback_step.store(0, Ordering::Relaxed);
    let reads = h.link.stats_reads.load(Ordering::Relaxed);
    assert!(wait_until(WAIT, || {
        h.link.stats_reads.load(Ordering::Relaxed) >= reads + 3
    }));
    clock.store(3_600, Ordering::Relaxed);
    h.link.set_snd_buf_pkts(SND_BUF_ALARM_PKTS + 64);
    assert!(wait_until(WAIT, || h.down.load(Ordering::Acquire)));
    clock.store(3_000 + silence_ms, Ordering::Relaxed);
    h.link.set_snd_buf_pkts(in_flight);
    h.link.reported_loss.store(lost, Ordering::Relaxed);
    *h.link.rtt_ms.lock() = rtt_ms;
    h.link.feedback_step.store(1, Ordering::Relaxed);
    let handles = h.worker().handles;
    assert!(wait_until(WAIT, || !h.down.load(Ordering::Acquire)
        && !handles.reconnect_in_flight.load(Ordering::Acquire)));
    (h, clock, handle)
}

#[test]
fn recovery_keyframe_counts_silence_from_peer_progress_not_the_alarm() {
    for (silence, expected) in [(751, true), (750, false)] {
        let (mut h, _, handle) = answered_after(silence);
        let pending = h.worker().handles.recovery_keyframe;
        let requested = pending.swap(false, Ordering::Acquire);
        h.ring.push(&ts_chunk(1), 3_000 + silence);
        assert!(wait_until(WAIT, || h.link.sent_len() == 1));
        assert!(h.shutdown(handle));
        assert!(matches!(
            h.drain_events().as_slice(),
            [Event::Status {
                streaming: true,
                ..
            }]
        ));
        assert!(!pending.load(Ordering::Acquire));
        assert_eq!(requested, expected, "silence {silence} ms");
    }
}

/// Whether an answer after `silence_ms` that names `lost` of 264 packets asks, at
/// 1501 ms latency.
fn asked_after(silence_ms: u64, rtt_ms: f64, lost: i64) -> bool {
    let (h, _, handle) = answered_with(silence_ms, rtt_ms, lost, SND_BUF_ALARM_PKTS + 64);
    let pending = h.worker().handles.recovery_keyframe;
    assert!(h.shutdown(handle));
    pending.load(Ordering::Acquire)
}

#[test]
fn recovery_keyframe_is_not_spent_on_few_losses_replaced_in_time() {
    for (silence_ms, rtt_ms, lost) in [(1_400, 5.0, 1), (1_400, 5.0, 131), (1_440, 60.0, 1)] {
        assert!(
            !asked_after(silence_ms, rtt_ms, lost),
            "{lost} lost, {silence_ms} ms silent, RTT {rtt_ms} ms"
        );
    }
}

#[test]
fn recovery_keyframe_follows_losses_that_are_many_or_replaced_too_late() {
    for (silence_ms, rtt_ms, lost) in [(1_501, 5.0, 1), (1_441, 60.0, 1), (1_400, 5.0, 132)] {
        assert!(
            asked_after(silence_ms, rtt_ms, lost),
            "{lost} lost, {silence_ms} ms silent, RTT {rtt_ms} ms"
        );
    }
}

#[test]
fn recovery_keyframe_old_answer_cannot_spend_the_replacement_interval() {
    let (h, clock, handle) = answered_after(1_000);
    let handles = h.worker().handles;
    assert!(handles.recovery_keyframe.load(Ordering::Acquire));
    let encoder = gst::ElementFactory::make("identity").build().unwrap();
    let requests = count_requests(&encoder);
    encoder.set_state(gst::State::Playing).unwrap();
    let mut tick = crate::engine::lifecycle::recovery_keyframes(&encoder, 30.0, &handles);
    h.link.set_up(false);
    h.ring.push(&ts_chunk(1), 4_000);
    assert!(wait_until(WAIT, || {
        let inner = h.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session.reconnect.next_attempt_at_ms() == Some(5_000)
    }));
    let (entered, offer) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let mut first = true;
    *h.link.on_send.lock() = Some(Box::new(move || {
        if std::mem::take(&mut first) {
            entered.send(()).unwrap();
            held.recv_timeout(WAIT).unwrap();
        }
        true
    }));
    h.link.set_up(true);
    clock.store(5_000, Ordering::Relaxed);
    offer.recv_timeout(WAIT).unwrap();
    tick(Duration::from_millis(5_000));
    let early = requests.load(Ordering::Acquire);
    release.send(()).unwrap();
    assert!(wait_until(WAIT, || {
        handles.recovery_keyframe.load(Ordering::Acquire)
    }));
    tick(Duration::from_millis(5_020));
    assert!(h.shutdown(handle));
    encoder.set_state(gst::State::Null).unwrap();
    assert_eq!(early, 0);
    assert_eq!(requests.load(Ordering::Acquire), 1);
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
fn recovery_keyframe_excludes_disk_even_after_return_to_live() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_owned(), 1 << 20));
    let h = Harness::new(true, Some(spool.clone()), None);
    spool.set_engaged(true);
    spool.write_chunk(&ts_chunk(1)).unwrap();
    h.reconnect_request.store(true, Ordering::Release);
    let clock = Arc::new(AtomicU64::new(0));
    let mut worker = h.worker();
    worker.ctx.clock = Some(clock.clone());
    let pending = worker.handles.recovery_keyframe.clone();
    let handle = thread::spawn(move || egress_loop(worker));
    assert!(wait_until(WAIT, || first_retry_scheduled(&h)));
    clock.store(1_000, Ordering::Relaxed);
    assert!(wait_until(WAIT, || !spool.is_engaged()));
    assert_eq!(h.liveness.count(), 1);
    assert!(!pending.load(Ordering::Acquire));
    h.ring.push(&ts_chunk(2), 1_000);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    assert!(h.shutdown(handle));
    assert!(!pending.load(Ordering::Acquire));
    assert_eq!(h.liveness.count(), 2);
}

fn replacement_request(protocol: RelayProtocol, profile: &str, passthrough: bool) -> bool {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    h.engine.cfg.lock().srt.relay_protocol = protocol;
    {
        let mut inner = h.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.active_profile = profile.into();
        if passthrough {
            session.encoder = None;
        }
    }
    let worker = h.worker();
    assert_eq!(worker.send_ring_chunk(&ts_chunk(1)), EgressOutcome::Sent);
    worker.on_ring_sent(&mut Some(Resume::Replacement));
    worker.handles.recovery_keyframe.load(Ordering::Acquire)
}

#[test]
fn recovery_keyframe_excludes_rist() {
    assert!(!replacement_request(RelayProtocol::Rist, "test", false));
}

#[test]
fn recovery_keyframe_excludes_rtmp() {
    assert!(!replacement_request(RelayProtocol::Srt, "rtmp", false));
}

#[test]
fn recovery_keyframe_excludes_passthrough() {
    assert!(!replacement_request(
        RelayProtocol::Srtla,
        "libuvch264",
        true
    ));
}

#[test]
fn recovery_keyframe_includes_both_srt_roles_without_silence() {
    for protocol in [RelayProtocol::Srt, RelayProtocol::Srtla] {
        assert!(replacement_request(protocol, "test", false));
    }
}

#[test]
fn recovery_keyframe_rechecks_stop_after_claiming_replacement() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let worker = h.worker();
    let handles = &worker.handles;
    let encoder = gst::ElementFactory::make("identity").build().unwrap();
    let requests = count_requests(&encoder);
    encoder.set_state(gst::State::Playing).unwrap();
    let stop = crate::engine::authority::StopMedia::from_session(
        h.engine.inner.lock().session.as_ref().unwrap(),
    );
    let (entered, paused) = std::sync::mpsc::channel();
    let (resume, held) = std::sync::mpsc::channel();
    *handles.before_keyframe_claim.lock() = Some(Box::new(move || {
        entered.send(()).unwrap();
        held.recv_timeout(WAIT).unwrap();
    }));
    handles.recovery_keyframe.store(true, Ordering::Release);
    thread::scope(|scope| {
        let mut tick = crate::engine::lifecycle::recovery_keyframes(&encoder, 30.0, handles);
        scope.spawn(move || tick(Duration::ZERO));
        paused.recv_timeout(WAIT).unwrap();
        h.link.set_up(false);
        assert_eq!(worker.send_ring_chunk(&ts_chunk(1)), EgressOutcome::Failed);
        assert!(!handles.recovery_keyframe.load(Ordering::Acquire));
        h.link.set_up(true);
        *h.link.on_send.lock() = Some(Box::new(move || {
            stop.close();
            true
        }));
        assert_eq!(worker.send_ring_chunk(&ts_chunk(2)), EgressOutcome::Sent);
        worker.on_ring_sent(&mut Some(Resume::Replacement));
        assert!(handles.recovery_keyframe.load(Ordering::Acquire));
        resume.send(()).unwrap();
    });
    encoder.set_state(gst::State::Null).unwrap();
    assert!(!handles.recovery_keyframe.load(Ordering::Acquire));
    assert_eq!(requests.load(Ordering::Acquire), 0);
}

#[test]
fn recovery_keyframe_does_not_use_silence_before_counter_reset() {
    for missing in [false, true] {
        let (h, clock, handle) = answered_after(750);
        let handles = h.worker().handles;
        h.link.feedback_step.store(0, Ordering::Relaxed);
        h.link.set_snd_buf_pkts(SND_BUF_ALARM_PKTS + 64);
        assert!(wait_until(WAIT, || h.down.load(Ordering::Acquire)));
        clock.store(4_740, Ordering::Relaxed);
        if missing {
            h.link.feedback_active.store(false, Ordering::Relaxed);
        } else {
            h.link.feedback_counter.store(0, Ordering::Relaxed);
        }
        let reads = h.link.stats_reads.load(Ordering::Acquire);
        assert!(wait_until(WAIT, || {
            h.link.stats_reads.load(Ordering::Acquire) >= reads + 3
        }));
        clock.store(4_760, Ordering::Relaxed);
        h.link.feedback_active.store(true, Ordering::Relaxed);
        h.link.feedback_step.store(1, Ordering::Relaxed);
        assert!(wait_until(WAIT, || !h.down.load(Ordering::Acquire)
            && !handles.reconnect_in_flight.load(Ordering::Acquire)));
        assert!(h.shutdown(handle));
        assert!(!handles.recovery_keyframe.load(Ordering::Acquire));
    }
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
    let pending = h.worker().handles.recovery_keyframe;
    let observed = pending.clone();
    let mut first_offer = true;
    *h.link.on_send.lock() = Some(Box::new(move || {
        assert_eq!(
            observed.swap(false, Ordering::Acquire),
            !std::mem::take(&mut first_offer)
        );
        true
    }));
    h.link.set_up(true);
    h.link.set_snd_buf_pkts(0);
    clock.store(1_000, Ordering::Relaxed);
    assert!(wait_until(WAIT, || h.ring.stats().backlog_chunks == 0));
    assert!(h.shutdown(handle));
    let mut replay = first.clone();
    replay[5] = TS_DISCONTINUITY_BIT;
    assert_eq!(h.link.sent(), [first, replay, ts_chunk(2)]);
    assert!(!pending.load(Ordering::Acquire));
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
