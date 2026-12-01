use cerastream_transport::reconnect::{ReconnectStep, RECONNECT_DEFAULT_BASE_MS};
use cerastream_transport::ReconnectCancel;

use crate::engine::change_policy::ChangeDeadlines;

use super::*;

struct HeldConnector {
    starts: AtomicUsize,
    entered: Notify,
    candidate_closed: AtomicUsize,
}

impl Transport for HeldConnector {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        assert_eq!(self.starts.fetch_add(1, Ordering::SeqCst), 0);
        Ok(())
    }

    fn reconnect(
        &self,
        _: &TransportConfig,
        cancel: &ReconnectCancel,
    ) -> Result<(), TransportError> {
        self.entered.notify_one();
        // The guard deadline only ensures that a failing test cannot hang the
        // runtime's blocking-worker shutdown. A green run wakes on cancellation.
        let result = cancel.wait(Duration::from_secs(3));
        self.candidate_closed.fetch_add(1, Ordering::SeqCst);
        assert_eq!(result, Err(TransportError::ReconnectCancelled));
        result
    }

    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stop(&self) {}
}

async fn start_disconnected(
    connector: Arc<dyn Transport>,
    teardown_ms: u64,
) -> (
    Arc<Engine>,
    Server,
    Peer,
    Value,
    crate::engine::egress::EgressHandles,
) {
    gstreamer::init().unwrap();
    let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
    engine.origin -= Duration::from_millis(u64::from(RECONNECT_DEFAULT_BASE_MS));
    let engine = Arc::new(engine);
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms,
        ..ChangeDeadlines::PRODUCTION
    });
    engine.set_test_session_factory(Arc::new(move || Ok(Session::fake(Arc::clone(&connector)))));
    let server = Server::new(Arc::clone(&engine));
    let mut starter = Peer::connect(&server).await;
    let operator = Peer::connect(&server).await;
    let id = starter.prepare().await;
    let started = starter.call("start", start_with(&id)).await;
    assert_eq!(started["result"]["attempt_id"], id, "{started}");

    let egress = {
        // Arm the normal backoff against the offset clock. A failed send on the
        // real egress worker can now enter the connect without a real backoff.
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.reconnect.begin();
        assert_eq!(session.reconnect.poll(0), ReconnectStep::Wait);
        session
            .egress
            .ring
            .push(&[0x47; 188], engine.egress_ctx().now_ms());
        session.egress.clone()
    };
    (engine, server, operator, id, egress)
}

#[tokio::test]
async fn ordinary_stop_releases_without_waiting_for_a_held_reconnect() {
    let connector = Arc::new(HeldConnector {
        starts: AtomicUsize::new(0),
        entered: Notify::new(),
        candidate_closed: AtomicUsize::new(0),
    });
    let (_engine, _server, mut operator, _, egress) =
        start_disconnected(connector.clone(), 1_500).await;
    timeout(Duration::from_secs(5), connector.entered.notified())
        .await
        .expect("egress did not enter reconnect");
    let reply = operator.call("stop", Value::Null).await;
    assert_eq!(reply["result"], json!({"state":"idle"}), "{reply}");
    assert!(
        egress.finished.load(Ordering::Acquire),
        "Stop returned before egress finished"
    );
    assert_eq!(connector.candidate_closed.load(Ordering::SeqCst), 1);
}

struct BlockingConnector {
    entered: Notify,
    starts: AtomicUsize,
    connected: AtomicBool,
    release: parking_lot::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Transport for BlockingConnector {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        if self.starts.fetch_add(1, Ordering::SeqCst) != 0 {
            self.entered.notify_one();
            self.release
                .lock()
                .recv()
                .map_err(|_| TransportError::Connect(-3))?;
        }
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stop(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn ordinary_stop_keeps_start_fenced_during_a_noncancellable_connect() {
    let (release, held) = std::sync::mpsc::channel();
    let connector = Arc::new(BlockingConnector {
        entered: Notify::new(),
        starts: AtomicUsize::new(0),
        connected: AtomicBool::new(false),
        release: parking_lot::Mutex::new(held),
    });
    let (engine, _server, mut operator, id, egress) =
        start_disconnected(connector.clone(), 0).await;
    timeout(Duration::from_secs(5), connector.entered.notified())
        .await
        .expect("connect did not enter its noncancellable call");
    let reply = operator.call("stop", Value::Null).await;
    assert_eq!(
        reply["error"]["data"],
        json!({
            "code": "cerastream.state.stop_retiring",
            "attempt_id": id,
        })
    );
    assert!(!egress.finished.load(Ordering::Acquire));
    let replacement = operator
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert_eq!(
        replacement["error"]["data"]["code"],
        "cerastream.state.already_streaming"
    );

    release.send(()).unwrap();
    timeout(Duration::from_secs(5), engine.await_session_retirement())
        .await
        .unwrap();
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state":"idle"})
    );
    assert!(egress.finished.load(Ordering::Acquire));
    assert!(!connector.connected.load(Ordering::SeqCst));
}
