use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncReadExt, DuplexStream, ReadBuf};
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinSet;
use tokio_tungstenite::client_async;

use super::*;

const SOURCE_FAILURE: PreviewSourceFailure = PreviewSourceFailure::PipelineFailed;

struct StalledWriter {
    io: DuplexStream,
    stall: oneshot::Receiver<()>,
    attempted: Option<oneshot::Sender<()>>,
}

impl AsyncRead for StalledWriter {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for StalledWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if matches!(
            self.stall.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            return Pin::new(&mut self.io).poll_write(cx, buf);
        }
        if let Some(attempted) = self.attempted.take() {
            let _ = attempted.send(());
        }
        Poll::Pending
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

struct TestLeg {
    activation: PreviewActivation,
    deactivated: Notify,
}

impl LegControl for TestLeg {
    fn activate(&self, _: Option<&str>) -> PreviewActivation {
        self.activation.clone()
    }

    fn deactivate(&self) {
        self.deactivated.notify_one();
    }
}

struct Connection {
    client: WebSocketStream<DuplexStream>,
    handler: JoinSet<Result<(), ()>>,
    stall: Option<oneshot::Sender<()>>,
    attempted: oneshot::Receiver<()>,
}

async fn dial(server: &Arc<PreviewServer>) -> Connection {
    let (client, io) = tokio::io::duplex(4096);
    let (stall, stall_rx) = oneshot::channel();
    let (attempted_tx, attempted) = oneshot::channel();
    let mut handler = JoinSet::new();
    handler.spawn(Arc::clone(server).handle_conn(StalledWriter {
        io,
        stall: stall_rx,
        attempted: Some(attempted_tx),
    }));
    let (client, _) = within_test_deadline(client_async("ws://localhost", client))
        .await
        .expect("in-memory WebSocket handshake");
    Connection {
        client,
        handler,
        stall: Some(stall),
        attempted,
    }
}

async fn within_test_deadline<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(2), future)
        .await
        .expect("in-memory fixture did not reach the expected event")
}

async fn start(client: &mut WebSocketStream<DuplexStream>) {
    client
        .send(Message::text(r#"{"action":"start","tier":"webrtc"}"#))
        .await
        .unwrap();
}

async fn assert_released_while_stalled(
    server: &PreviewServer,
    leg: &TestLeg,
    connection: &mut Connection,
) {
    within_test_deadline(&mut connection.attempted)
        .await
        .expect("typed error reached the stalled writer");
    assert_eq!(
        server.registry.lock().await.active_count(),
        0,
        "the shared preview registry still holds the failed viewer during its write"
    );
    assert_eq!(server.remote_preview.lock().active_count(), 0);
    assert_eq!(server.publisher().receiver_count(), 0);
    within_test_deadline(leg.deactivated.notified()).await;
    assert!(
        connection.handler.try_join_next().is_none(),
        "the idle leg must deactivate before the stalled write returns"
    );
}

fn test_server(activation: PreviewActivation) -> (Arc<PreviewServer>, Arc<TestLeg>) {
    let leg = Arc::new(TestLeg {
        activation,
        deactivated: Notify::new(),
    });
    let server = PreviewServer::with_leg(320, 180, leg.clone()).with_timings(PreviewTimings {
        teardown_debounce: Duration::ZERO,
        ..PreviewTimings::default()
    });
    (Arc::new(server), leg)
}

#[tokio::test]
async fn source_failure_releases_active_demand_before_stalled_error_write() {
    gstreamer::init().unwrap();
    let (server, leg) = test_server(PreviewActivation::Active);
    let mut connection = dial(&server).await;
    start(&mut connection.client).await;
    let payload = b"media session ready".to_vec();
    connection
        .client
        .send(Message::Ping(payload.clone().into()))
        .await
        .unwrap();
    assert_eq!(
        within_test_deadline(connection.client.next())
            .await
            .unwrap()
            .unwrap(),
        Message::Pong(payload.into())
    );
    assert_eq!(server.registry.lock().await.active_count(), 1);
    assert_eq!(server.remote_preview.lock().active_count(), 1);
    assert_eq!(server.publisher().receiver_count(), 1);

    connection.stall.take().unwrap().send(()).unwrap();
    server
        .publisher()
        .send(PreviewEvent::SourceFailed(SOURCE_FAILURE))
        .unwrap();
    assert_released_while_stalled(&server, &leg, &mut connection).await;
}

#[tokio::test(start_paused = true)]
async fn activation_failure_releases_demand_before_stalled_error_write() {
    let (server, leg) = test_server(PreviewActivation::Failed(SOURCE_FAILURE));
    let mut connection = dial(&server).await;
    connection.stall.take().unwrap().send(()).unwrap();
    start(&mut connection.client).await;
    assert_released_while_stalled(&server, &leg, &mut connection).await;

    let joined = tokio::time::timeout(Duration::from_secs(6), connection.handler.join_next()).await;
    assert!(
        matches!(joined, Ok(Some(Ok(Ok(()))))),
        "stalled source-error write must time out and end the handler: {joined:?}"
    );
    let mut byte = [0];
    let received = within_test_deadline(connection.client.get_mut().read(&mut byte)).await;
    assert_eq!(
        received.expect("read the in-memory peer"),
        0,
        "the still-open client must see EOF without receiving a frame"
    );
    assert_eq!(server.registry.lock().await.active_count(), 0);
    assert_eq!(server.remote_preview.lock().active_count(), 0);
    assert_eq!(server.publisher().receiver_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn stalled_failed_control_writes_cannot_keep_the_socket_open() {
    #[derive(Debug)]
    enum Write {
        ServerPing,
        Pong,
        Close,
    }

    for kind in [Write::ServerPing, Write::Pong, Write::Close] {
        let (server, _) = test_server(PreviewActivation::Failed(SOURCE_FAILURE));
        let mut connection = dial(&server).await;
        start(&mut connection.client).await;
        assert_eq!(
            within_test_deadline(connection.client.next())
                .await
                .unwrap()
                .unwrap(),
            Message::text(SOURCE_FAILURE.to_json())
        );
        assert!(matches!(
            within_test_deadline(connection.client.next()).await,
            Some(Ok(Message::Ping(_)))
        ));
        connection.stall.take().unwrap().send(()).unwrap();

        let incoming = match kind {
            Write::ServerPing => None,
            Write::Pong => Some(Message::Ping(b"heartbeat".to_vec().into())),
            Write::Close => Some(Message::Close(None)),
        };
        if let Some(message) = incoming {
            connection.client.send(message).await.unwrap();
        } else {
            tokio::time::advance(PreviewTimings::default().ping_interval).await;
        }
        within_test_deadline(&mut connection.attempted)
            .await
            .expect("control frame reached the stalled writer");
        assert!(connection.handler.try_join_next().is_none());
        let joined =
            tokio::time::timeout(Duration::from_secs(6), connection.handler.join_next()).await;
        assert!(
            matches!(joined, Ok(Some(Ok(Ok(()))))),
            "stalled {kind:?} must time out while the client is still open: {joined:?}"
        );
    }
}
