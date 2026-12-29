use std::sync::mpsc;

use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::StopParams;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;
use crate::engine::buffering::drain_step;
use crate::engine::egress::Resume;
use crate::engine::start_attempt::LegacyStream;

const BOUND: Duration = Duration::from_secs(5);

#[test]
fn operator_tail_checks_the_original_deadline_before_each_offer() {
    gst::init().unwrap();
    let h = Harness::new(true, None, None);
    let handles = h.worker().handles;
    let mut first = ts_chunk(0);
    first[1] = 0x40;
    first[4..13].copy_from_slice(&[0, 0, 1, 0xe0, 0, 0, 0x80, 0, 0]);
    h.ring.push(&first, 0);
    h.ring.push(&ts_chunk(7), 0);
    h.ring.push(&ts_chunk(14), 0);
    let link = Arc::downgrade(&h.link);
    *h.link.on_send.lock() = Some(Box::new(move || {
        if !handles.sends_closed.load(Ordering::Acquire) {
            // The second offer succeeds after the original 100 ms window.
            link.upgrade()
                .unwrap()
                .block_sends_for(Duration::from_millis(110));
            *handles.operator_stop.lock() = Some(Instant::now());
            handles.sends_closed.store(true, Ordering::Release);
        }
        true
    }));
    let worker = h.spawn_worker();
    assert!(join_bounded(worker, &h.finished, BOUND));
    assert_eq!(h.link.sent(), [first, ts_chunk(7)]);
    assert!(!h.reconnect_request.load(Ordering::Acquire));
}

async fn failure_after_match(replay: bool) {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(open_spool(dir.path().to_path_buf(), 1 << 20));
    let h = Harness::new(true, Some(Arc::clone(&spool)), None);
    let stream = LegacyStream::new().unwrap();
    let target = stream.id.clone();
    {
        let mut inner = h.engine.inner.lock();
        inner.legacy_stream = Some(stream);
        inner.change_in_flight = true;
        inner.session.as_mut().unwrap().draining = replay;
    }
    let worker = h.worker();
    if replay {
        spool.write_chunk(&ts_chunk(1)).unwrap();
        spool.set_engaged(true);
    } else {
        h.ring.push(&ts_chunk(1), 0);
    }

    let lifecycle = h.engine.lifecycle.lock().await;
    let (entered, at_send) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let mut entered = Some(entered);
    *h.link.on_send.lock() = Some(Box::new(move || {
        entered.take().unwrap().send(()).unwrap();
        held.recv_timeout(BOUND).unwrap();
        false
    }));
    let (finished, completed) = oneshot::channel();
    let sender = thread::spawn(move || {
        if replay {
            drain_step(
                &worker.ctx,
                &worker.handles.stop,
                None,
                Some(&worker.handles.ring),
            );
        } else {
            let mut buf = Vec::new();
            worker
                .handles
                .ring
                .next_unsent(&mut buf, Duration::ZERO)
                .unwrap();
            worker.send_ring_chunk(&buf);
        }
        finished.send(()).unwrap();
    });
    timeout(BOUND, at_send).await.unwrap().unwrap();
    let stop = h.engine.stop_impl(Some(StopParams {
        attempt_id: Some(target),
        cause: Some(StopCause::Operator),
        ..StopParams::default()
    }));
    tokio::pin!(stop);
    tokio::select! {
        biased;
        result = &mut stop => panic!("Stop completed before lifecycle handover: {result:?}"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(
        h.engine.inner.lock().authority().stop_cause,
        Some(StopCause::Operator)
    );
    release.send(()).unwrap();
    timeout(BOUND, completed).await.unwrap().unwrap();
    sender.join().unwrap();
    let appended = spool.read_chunk().unwrap();
    let reconnect = h.reconnect_request.load(Ordering::Acquire);

    drop(lifecycle);
    timeout(BOUND, &mut stop).await.unwrap().unwrap();
    assert!(
        appended.is_none(),
        "a send failed after match and appended to disk"
    );
    assert!(
        !reconnect,
        "a send failed after match and requested reconnect"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_failed_live_send_does_not_spool_or_reconnect() {
    failure_after_match(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_failed_replay_does_not_request_reconnect() {
    failure_after_match(true).await;
}

#[test]
fn a_send_returning_after_quarantine_does_not_announce_resume() {
    gst::init().unwrap();
    let mut h = Harness::new(true, None, None);
    let mut stream = LegacyStream::new().unwrap();
    stream.mark_committed();
    h.engine.inner.lock().legacy_stream = Some(stream);
    let worker = EgressWorker {
        ctx: h.engine.egress_ctx(),
        ..h.worker()
    };
    let payload = ts_chunk(1);
    let mut resume_pending = Some(Resume::Replacement);
    assert_eq!(worker.send_ring_chunk(&payload), EgressOutcome::Sent);
    worker.on_ring_sent(&mut resume_pending);
    assert!(matches!(
        h.drain_events().as_slice(),
        [Event::Status {
            streaming: true,
            ..
        }]
    ));

    // This callback runs after admission but before send returns successfully.
    let engine = Arc::clone(&h.engine);
    *h.link.on_send.lock() = Some(Box::new(move || {
        let mut inner = engine.inner.lock();
        inner.record_untargeted_stop();
        engine.quarantine_current(&mut inner);
        assert!(inner.quarantined());
        true
    }));
    h.down.store(true, Ordering::Release);
    resume_pending = Some(Resume::Replacement);
    assert_eq!(worker.send_ring_chunk(&payload), EgressOutcome::Sent);
    h.drain_events();
    worker.on_ring_sent(&mut resume_pending);
    let events = h.drain_events();
    assert!(
        events.is_empty(),
        "a send announced resume after terminal quarantine: {events:?}"
    );
}
