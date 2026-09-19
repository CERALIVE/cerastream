#![cfg(feature = "preview")]

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use cerastream_core::preview::{LegControl, PreviewActivation, PreviewServer};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct DemandLeg {
    current: AtomicUsize,
    starts: AtomicUsize,
}

impl LegControl for DemandLeg {
    fn activate(&self, _: Option<&str>) -> PreviewActivation {
        PreviewActivation::Active
    }
    fn deactivate(&self) {}
    fn mse_consumer_started(&self) {
        self.current.fetch_add(1, Ordering::SeqCst);
        self.starts.fetch_add(1, Ordering::SeqCst);
    }
    fn mse_consumer_stopped(&self) {
        self.current.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn only_mse_websockets_hold_muxer_demand_over_twenty_cycles() {
    let leg = Arc::new(DemandLeg::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    let server = Arc::new(PreviewServer::with_leg(640, 360, leg.clone()));
    let serving = tokio::spawn(server.serve(listener));
    for cycle in 0..20 {
        for (tier, expected) in [("webcodecs", 0), ("mse", 1)] {
            let (mut ws, _) = tokio_tungstenite::connect_async(&url)
                .await
                .expect("connect");
            ws.send(Message::text(format!(
                r#"{{"action":"start","tier":"{tier}"}}"#
            )))
            .await
            .expect("start");
            let first = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("opened consumer ping")
                .expect("frame")
                .expect("valid frame");
            assert!(matches!(first, Message::Ping(_)));
            assert_eq!(
                leg.current.load(Ordering::SeqCst),
                expected,
                "{tier} cycle {cycle}"
            );
            ws.close(None).await.expect("close");
            tokio::time::timeout(Duration::from_secs(2), async {
                while leg.current.load(Ordering::SeqCst) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("demand released");
        }
    }
    assert_eq!(leg.starts.load(Ordering::SeqCst), 20);
    serving.abort();
    assert!(serving
        .await
        .expect_err("listener cancelled")
        .is_cancelled());
}
