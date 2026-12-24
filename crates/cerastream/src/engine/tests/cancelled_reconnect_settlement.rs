use super::*;

#[tokio::test]
async fn cancelled_reconnect_stays_held_until_stop_is_recorded_as_released() {
    let connector = Arc::new(HeldConnector {
        starts: AtomicUsize::new(0),
        entered: Notify::new(),
        cancelled: Notify::new(),
        candidate_closed: AtomicUsize::new(0),
    });
    let (engine, server, mut operator, id, egress) =
        start_disconnected(connector.clone(), 0, &[0x47; 188], None).await;

    // Keep the session owned even after the dial observes cancellation.
    let (release, held) = oneshot::channel();
    engine.inner.lock().session.as_mut().unwrap().audio_thread =
        Some(std::thread::spawn(move || {
            let _released = held.blocking_recv();
        }));
    timeout(Duration::from_secs(5), connector.entered.notified())
        .await
        .expect("egress did not enter reconnect");
    // Move only the health sample past the no-send grace; the real connector
    // is still at its cancellation checkpoint, not advancing wall time.
    let during_dial = engine.egress_ctx().now_ms() + 6_000;
    egress.ring.push(&[0x47; 188], during_dial);
    assert!(engine.watchdog_healthy_at(during_dial));
    let stop = operator.call("stop", Value::Null).await;
    assert_eq!(
        stop["error"]["data"],
        json!({"code": "cerastream.state.stop_retiring", "attempt_id": id}),
        "{stop}"
    );
    timeout(Duration::from_secs(5), connector.cancelled.notified())
        .await
        .expect("Stop did not cancel the in-flight reconnect");
    assert!(!engine.watchdog_healthy_at(during_dial));
    let retiring = authority_view(&server).await;
    assert_eq!(retiring["state"], "stopping", "{retiring}");
    assert_eq!(retiring["stream_id"], id, "{retiring}");
    assert_eq!(retiring["vacant"], false, "held: {retiring}");

    release.send(()).unwrap();
    timeout(Duration::from_secs(5), engine.await_session_retirement())
        .await
        .expect("retirement did not settle after release");
    let settled = authority_view(&server).await;
    assert_eq!(settled["state"], "idle", "{settled}");
    assert_eq!(settled["vacant"], true, "released: {settled}");
    assert_eq!(settled["last_end"]["stream_id"], id, "{settled}");
    assert_eq!(settled["last_end"]["outcome"], "released", "{settled}");
    assert_eq!(settled["last_end"]["cause"], "client", "{settled}");
    assert!(
        engine.watchdog_healthy_at(during_dial),
        "settled Idle can notify"
    );
}
