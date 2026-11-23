#![cfg(feature = "webrtc")]

#[path = "webrtc_lifecycle/census.rs"]
mod census;
#[path = "webrtc_lifecycle/peer.rs"]
mod peer;

use cerastream_core::preview::{
    AccessUnit, LegControl, PreviewActivation, PreviewEvent, PreviewServer, PreviewSourceFailure,
    PreviewTimings,
};
use futures_util::{SinkExt, StreamExt};
use gst::prelude::*;
use gstreamer as gst;
use peer::{Answerer, AnswererSig};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Clone, Copy, Debug)]
enum Arm {
    Connected,
    Unanswered,
}

fn encoded_frames() -> Vec<AccessUnit> {
    let pipeline = gst::parse::launch(
        "videotestsrc num-buffers=60 ! video/x-raw,width=320,height=180,framerate=30/1 \
         ! x264enc tune=zerolatency key-int-max=15 ! h264parse \
         ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=frames sync=false",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline
        .by_name("frames")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let mut frames = Vec::new();
    for index in 0..60 {
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .expect("encoded AU");
        let buffer = sample.buffer().unwrap();
        frames.push(AccessUnit::new(
            !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
            index * 33_333,
            buffer.map_readable().unwrap().as_slice().to_vec(),
        ));
    }
    pipeline.set_state(gst::State::Null).unwrap();
    frames
}

async fn start_socket(addr: std::net::SocketAddr) -> ClientSocket {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .unwrap();
    ws.send(Message::text(r#"{"action":"start","tier":"webrtc"}"#))
        .await
        .unwrap();
    ws
}

async fn open_peer(addr: std::net::SocketAddr, arm: Arm) -> (ClientSocket, Option<Answerer>) {
    let mut ws = start_socket(addr).await;
    let answerer = match arm {
        Arm::Connected => Some(Answerer::new()),
        Arm::Unanswered => None,
    };
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    let mut connected = false;
    let mut offered = false;
    let mut unanswered_ticks = 0;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                frame = ws.next() => {
                    let Message::Text(text) = frame.expect("server remains open").unwrap() else { continue; };
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    match frame["type"].as_str().unwrap() {
                        "webrtc-offer" => {
                            offered = true;
                            if let Some(peer) = &answerer {
                                peer.accept_offer_and_answer(frame["sdp"].as_str().unwrap());
                            }
                        }
                        "webrtc-ice" => if let Some(peer) = &answerer {
                            peer.add_remote_ice(u32::try_from(frame["sdpMLineIndex"].as_u64().unwrap()).unwrap(),
                                frame["candidate"].as_str().unwrap());
                        },
                        "webrtc-connected" => connected = true,
                        other => panic!("unexpected WebRTC frame: {other}: {frame}"),
                    }
                }
                _ = tick.tick() => {
                    if let Some(peer) = &answerer {
                        while let Ok(signal) = peer.rx.try_recv() {
                            let frame = match signal {
                                AnswererSig::Answer(sdp) => serde_json::json!({"action":"webrtc-answer", "sdp":sdp}),
                                AnswererSig::LocalIce(mline, candidate) => serde_json::json!({
                                    "action":"webrtc-ice", "sdpMLineIndex":mline, "candidate":candidate}),
                            };
                            ws.send(Message::text(frame.to_string())).await.unwrap();
                        }
                        if connected && peer.received.load(Ordering::Relaxed) >= 60 { break; }
                    } else if offered {
                        unanswered_ticks += 1;
                        if unanswered_ticks >= 60 { break; }
                    }
                }
            }
        }
    }).await.expect("negotiation/media deadline");
    (ws, answerer)
}

async fn stop_socket(mut ws: ClientSocket, arm: Arm) {
    match arm {
        Arm::Connected => ws
            .send(Message::text(r#"{"action":"webrtc-stop"}"#))
            .await
            .unwrap(),
        Arm::Unanswered => ws.close(None).await.unwrap(),
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("server teardown");
}

async fn cycle(server: &PreviewServer, addr: std::net::SocketAddr, arm: Arm) {
    let (ws, answerer) = open_peer(addr, arm).await;
    stop_socket(ws, arm).await;
    drop(answerer);
    assert_eq!(
        server.publisher().receiver_count(),
        0,
        "WS receivers released"
    );
}

#[derive(Default)]
struct OmissibleLeg {
    omitted: AtomicBool,
    activations: AtomicUsize,
}

impl LegControl for OmissibleLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        self.activations.fetch_add(1, Ordering::Relaxed);
        self.session_failure()
            .map_or(PreviewActivation::Active, PreviewActivation::Failed)
    }

    fn session_failure(&self) -> Option<PreviewSourceFailure> {
        self.omitted
            .load(Ordering::Acquire)
            .then_some(PreviewSourceFailure::PipelineFailed)
    }

    fn deactivate(&self) {}
}

async fn preview_before_omission(
    leg: Arc<OmissibleLeg>,
) -> (
    Arc<PreviewServer>,
    std::net::SocketAddr,
    tokio::task::JoinSet<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    gst::init().unwrap();
    let frames = encoded_frames();
    let server = Arc::new(
        PreviewServer::with_leg(320, 180, leg).with_timings(PreviewTimings {
            teardown_debounce: Duration::from_secs(30),
            ..PreviewTimings::default()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(Arc::clone(&server).serve(listener));
    let tx = server.publisher();
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    tasks.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let mut index = 0;
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                _ = tick.tick() => {
                    let _ = tx.send(PreviewEvent::Au(frames[index % frames.len()].clone()));
                    index += 1;
                }
            }
        }
    });
    (server, addr, tasks, stop)
}

async fn assert_pipeline_failed(ws: &mut ClientSocket, allow_inflight_ice: bool) {
    let event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let Message::Text(text) = ws.next().await.expect("preview frame").unwrap() else {
                continue;
            };
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            if allow_inflight_ice && event["type"] == "webrtc-ice" {
                continue;
            }
            break event;
        }
    })
    .await
    .expect("missing pipeline-failed hint for omitted live preview");
    assert_eq!(
        event,
        serde_json::json!({"type":"preview-error", "reason":"pipeline-failed"})
    );
}

async fn assert_failure_socket_stays_open(ws: &mut ClientSocket) {
    let payload = b"failure-keepalive".to_vec();
    ws.send(Message::Ping(payload.clone().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ws
                .next()
                .await
                .expect("failure control socket remains open")
                .unwrap()
            {
                Message::Ping(_) => {}
                Message::Pong(reply) => {
                    assert_eq!(reply.as_ref(), payload);
                    break;
                }
                other => panic!("unexpected frame after typed failure: {other:?}"),
            }
        }
    })
    .await
    .expect("failed preview still answers control pings");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_live_preview_reports_failure_to_established_webrtc() {
    let leg = Arc::new(OmissibleLeg::default());
    let (server, addr, mut tasks, stop) = preview_before_omission(Arc::clone(&leg)).await;
    let (mut ws, _peer) = open_peer(addr, Arm::Connected).await;

    stop.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap();
    leg.omitted.store(true, Ordering::Release);
    server
        .publisher()
        .send(PreviewEvent::SourceFailed(
            PreviewSourceFailure::PipelineFailed,
        ))
        .expect("established viewer subscribed before omission");

    assert_pipeline_failed(&mut ws, true).await;
    assert_failure_socket_stays_open(&mut ws).await;
    tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_live_preview_reports_failure_on_warm_webrtc_reconnect() {
    let leg = Arc::new(OmissibleLeg::default());
    let (server, addr, mut tasks, stop) = preview_before_omission(Arc::clone(&leg)).await;
    let (ws, _peer) = open_peer(addr, Arm::Connected).await;
    stop_socket(ws, Arm::Connected).await;

    stop.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap();
    leg.omitted.store(true, Ordering::Release);
    assert!(
        server
            .publisher()
            .send(PreviewEvent::SourceFailed(
                PreviewSourceFailure::PipelineFailed
            ))
            .is_err(),
        "no subscriber can retain the edge before reconnect"
    );
    let mut rejoin = start_socket(addr).await;

    assert_pipeline_failed(&mut rejoin, false).await;
    assert_failure_socket_stays_open(&mut rejoin).await;
    assert_eq!(
        leg.activations.load(Ordering::Relaxed),
        1,
        "warm rejoin must not rebuild the leg"
    );
    tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_preview_ws_releases_every_bin_over_connected_and_unanswered_cycles() {
    gst::init().unwrap();
    for factory in [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "rtph264pay",
        "x264enc",
    ] {
        assert!(
            gst::ElementFactory::find(factory).is_some(),
            "required fixture plugin: {factory}"
        );
    }
    // Given one unchanged producer and the real PreviewServer / ws::run_session path.
    let frames = encoded_frames();
    let census: census::Census = gst::glib::Object::new();
    let server = Arc::new(PreviewServer::new(320, 180));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(Arc::clone(&server).serve(listener));
    let tx = server.publisher();
    tasks.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let mut index = 0;
        loop {
            tick.tick().await;
            let _ = tx.send(PreviewEvent::Au(frames[index % frames.len()].clone()));
            index += 1;
        }
    });
    for arm in [Arm::Connected, Arm::Unanswered] {
        for index in 0..20 {
            // When the client stops a connected session or closes without answering.
            cycle(&server, addr, arm).await;
            let bins = census.take();
            assert_eq!(
                bins.len(),
                1,
                "census must observe this session, not a vacuous zero"
            );
            // Then the actual server-owned bin, not a test-owned consumer, finalizes.
            tokio::time::timeout(Duration::from_secs(3), async {
                while bins.iter().any(|bin| bin.upgrade().is_some()) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("retained server webrtcbin after detach");
            eprintln!("WS arm={arm:?} cycle={index} observed=1 retained=0");
        }
    }
    tasks.shutdown().await;
}
