use super::*;
use std::sync::{mpsc, Arc};

const OBSERVE: Duration = Duration::from_secs(2);

#[test]
fn zero_budget_poll_does_not_join_a_worker_still_exiting() {
    // Given an acknowledged NULL operation whose worker has not yet exited.
    let (tx, done) = mpsc::channel();
    let (exit, wait) = mpsc::channel::<()>();
    let (entered, ready) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(true).expect("NULL acknowledged");
        entered.send(()).expect("exit gate entered");
        let _ = wait.recv();
    });
    ready.recv_timeout(OBSERVE).expect("worker at exit gate");
    let mut cleanup = Cleanup::InFlight(Box::new(CleanupWorker { done, worker }));
    let (returned, result) = mpsc::channel();
    // When a supervision poll observes the acknowledgement before thread exit.
    let poller = std::thread::spawn(move || {
        returned
            .send(cleanup.wait(Some(Duration::ZERO)))
            .expect("poll result");
        cleanup
    });
    let polled = result.recv_timeout(OBSERVE);
    drop(exit);
    let mut cleanup = poller.join().expect("poller");
    let released = cleanup.wait(Some(OBSERVE));
    // Then the poll refuses an unfinished join without blocking, and later reaps it.
    assert_eq!(polled, Ok(false));
    assert!(released);
}

#[test]
fn zero_budget_poll_does_not_wait_for_the_cleanup_mutex() {
    // Given another caller holding the cleanup lock during a bounded wait.
    gst::init().expect("GStreamer");
    let idle = Arc::new(IdlePreviewPipeline::realize(&GraphSpec::new()).expect("pipeline"));
    let guard = idle.cleanup.lock();
    let other = Arc::clone(&idle);
    let (returned, result) = mpsc::channel();
    // When a supervision poll races that caller.
    let poller = std::thread::spawn(move || {
        returned
            .send(other.stop_bounded(Duration::ZERO))
            .expect("poll result");
    });
    let polled = result.recv_timeout(OBSERVE);
    drop(guard);
    poller.join().expect("poller");
    assert!(idle.stop_bounded(OBSERVE));
    // Then contention means unresolved, not a blocking lock acquisition.
    assert_eq!(polled, Ok(false));
}

#[test]
fn zero_budget_poll_keeps_native_mse_stop_off_the_caller() {
    // Given an MSE pipeline held inside its real NULL transition.
    gst::init().expect("GStreamer");
    let mut idle = IdlePreviewPipeline::realize(&GraphSpec::new()).expect("pipeline");
    let muxer = IdleMseMuxer::start(&crate::preview::mse_muxer_spec()).expect("MSE");
    let pipeline = muxer.realized.pipeline();
    pipeline.set_auto_flush_bus(false);
    pipeline.set_state(gst::State::Ready).expect("READY");
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let gate = Mutex::new(Some(wait));
    pipeline
        .bus()
        .expect("bus")
        .set_sync_handler(move |_, msg| {
            if let gst::MessageView::StateChanged(state) = msg.view() {
                if state.current() == gst::State::Null {
                    let wait = gate.lock().take();
                    if let Some(wait) = wait {
                        entered.send(()).expect("MSE stop entered");
                        let _ = wait.recv();
                    }
                }
            }
            gst::BusSyncReply::Drop
        });
    idle.set_mse_muxer(muxer);
    let idle = Arc::new(idle);
    let other = Arc::clone(&idle);
    let (returned, result) = mpsc::channel();
    // When the zero-budget call initiates that release.
    let poller = std::thread::spawn(move || {
        returned
            .send(other.stop_bounded(Duration::ZERO))
            .expect("poll result");
    });
    let entered = ready.recv_timeout(OBSERVE);
    let polled = result.recv_timeout(OBSERVE);
    drop(release);
    poller.join().expect("poller");
    let released = idle.stop_bounded(OBSERVE);
    // Then even MSE teardown runs on the retained worker, never the poll thread.
    assert_eq!(entered, Ok(()));
    assert_eq!(polled, Ok(false));
    assert!(released);
}
