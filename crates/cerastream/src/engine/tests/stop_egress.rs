use std::sync::mpsc;

use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::StopParams;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;
use crate::engine::buffering::drain_step;
use crate::engine::start_attempt::LegacyStream;

const BOUND: Duration = Duration::from_secs(5);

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
