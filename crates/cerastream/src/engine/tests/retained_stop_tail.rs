use super::*;

use crate::engine::egress_signals::SND_BUF_ALARM_PKTS;

struct UnacknowledgedSender {
    replacement: PublishedSender,
    accepted: AtomicBool,
    apply_result: parking_lot::Mutex<Option<oneshot::Receiver<()>>>,
}

impl Transport for UnacknowledgedSender {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
        self.replacement.start(cfg)
    }

    fn reconnect(
        &self,
        cfg: &TransportConfig,
        cancel: &ReconnectCancel,
    ) -> Result<(), TransportError> {
        self.replacement.reconnect(cfg, cancel)?;
        let apply_result = self.apply_result.lock().take().unwrap();
        apply_result.blocking_recv().unwrap();
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        if self.replacement.usable.load(Ordering::Acquire) {
            return self.replacement.send(payload);
        }
        // The old socket accepts media but never delivers it to the receiver.
        self.accepted.store(true, Ordering::Release);
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        if !self.accepted.load(Ordering::Acquire) || self.replacement.usable.load(Ordering::Acquire)
        {
            return Err(TransportError::NotConnected);
        }
        Ok(TransportStats {
            rtt_ms: 5.0,
            send_buf_pkts: Some(SND_BUF_ALARM_PKTS),
            ..TransportStats::default()
        })
    }

    fn stop(&self) {
        self.replacement.stop();
    }
}

#[tokio::test]
async fn ordinary_stop_replays_unacknowledged_tail_from_an_empty_unsent_queue() {
    let (wire, receiver) = UnixDatagram::pair().unwrap();
    receiver.set_nonblocking(true).unwrap();
    let receiver = tokio::net::UnixDatagram::from_std(receiver).unwrap();
    let (apply, apply_result) = oneshot::channel();
    let connector = Arc::new(UnacknowledgedSender {
        replacement: PublishedSender {
            wire,
            published: Notify::new(),
            usable: AtomicBool::new(false),
        },
        accepted: AtomicBool::new(false),
        apply_result: parking_lot::Mutex::new(Some(apply_result)),
    });
    let mut tail = [0u8; 188];
    tail[..5].copy_from_slice(&[0x47, 0x01, 0x00, 0x30, 1]);
    tail[6..19].copy_from_slice(b"retained-tail");
    let dir = tempfile::tempdir().unwrap();
    let spool = Arc::new(crate::engine::transport_survivability_tests::open_spool(
        dir.path().to_owned(),
        1 << 20,
    ));
    let (engine, server, mut operator, id, egress) =
        start_disconnected(connector.clone(), 4_000, &tail, Some(spool.clone())).await;
    let mut observer = Peer::connect(&server).await;
    let subscribed = observer
        .call(
            "subscribe-events",
            json!({"topics":["status"],"snapshot":false}),
        )
        .await;
    assert_eq!(subscribed["result"]["subscribed"], json!(["status"]));
    timeout(
        Duration::from_secs(5),
        connector.replacement.published.notified(),
    )
    .await
    .expect("send-buffer alarm did not publish a replacement");
    let stats = egress.ring.stats();
    assert_eq!((stats.retained_chunks, stats.backlog_chunks), (1, 0));
    assert!(
        engine.inner.lock().session.is_some(),
        "Stop has not run yet"
    );

    // Either Stop waits for the result with the ring open, or it closes the
    // ring too early. Release the result at that decision, not after a sleep.
    let (observed, wait_for_receiver) = oneshot::channel();
    let stop = Arc::clone(&egress.stop);
    *egress.ring_drain_checkpoint.lock() = Some(Box::new(move || {
        let _applied = apply.send(());
        if !stop.load(Ordering::Acquire) {
            let _observed = wait_for_receiver.blocking_recv();
        }
    }));
    operator.send("stop", Value::Null).await;
    let stopping = observer.next().await;
    assert_eq!(stopping["params"]["state"], "stopping");
    assert_eq!(stopping["params"]["attempt_id"], id);

    let mut received = [0; 189];
    let (len, reply) = tokio::select! {
        bytes = receiver.recv(&mut received) => {
            observed.send(()).unwrap();
            (bytes, operator.next().await)
        }
        reply = operator.next() => (receiver.try_recv(&mut received), reply),
    };
    assert_eq!(reply["result"], json!({"state":"idle"}));
    assert_eq!(observer.next().await["params"]["state"], "idle");
    let len = len.expect("Stop returned Idle without replaying the unacknowledged tail");
    tail[5] = 0x80; // The first packet replayed onto a replacement carries a discontinuity.
    assert_eq!(&received[..len], &tail);
    assert!(!spool.is_engaged());
}
