use super::watchdog_reconnect::Manager;
use super::*;
use crate::engine::buffering::drain_step;
use cerastream_transport::reconnect::ReconnectOutcome;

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
    *h.link.on_send.lock() = Some(Box::new(move || {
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

    assert_eq!(h.link.sent_len(), usize::from(ACCEPTED_CHUNKS) + 1);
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
