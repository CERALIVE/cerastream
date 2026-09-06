use super::*;

#[test]
fn close_drains_a_blocked_encoder_query() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let h = Harness::with_query_hook(move || {
        entered_tx.send(()).unwrap();
        release_rx.lock().recv().unwrap();
    });
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let router = Arc::clone(&h.router);
    let pad = h.input.clone();
    let caps = h.caps.clone();
    let query = std::thread::spawn(move || {
        let mut query = gst::query::Allocation::new(Some(&caps), true);
        assert!(pad.query(&mut query));
    });
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    assert!(router.route.accepting.try_lock().is_none());
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let closing = std::thread::spawn(move || {
        router.close();
        closed_tx.send(()).unwrap();
    });
    assert!(closed_rx.try_recv().is_err());
    release_tx.send(()).unwrap();
    query.join().unwrap();
    closing.join().unwrap();
    closed_rx.recv().unwrap();
    let mut query = gst::query::Allocation::new(Some(&h.caps), true);
    assert!(!h.input.query(&mut query));
}

#[test]
fn a_new_session_does_not_reuse_a_previous_pool() {
    let first = {
        let h = Harness::new();
        h.pipeline.set_state(gst::State::Paused).unwrap();
        h.allocation(&h.input)
    };
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let second = h.allocation(&h.input);
    assert_ne!(
        first.allocation_pools().next().unwrap().0,
        second.allocation_pools().next().unwrap().0
    );
}

#[test]
fn non_allocation_queries_are_unchanged() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let mut query = gst::query::Caps::new(Some(&h.caps));
    assert!(h.input.query(&mut query));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}
