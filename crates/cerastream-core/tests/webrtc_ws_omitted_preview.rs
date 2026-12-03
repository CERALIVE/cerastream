//! A live session whose optional preview tap was omitted (RK3588 with no
//! available hardware encoder) must report the existing typed failure to WebRTC
//! viewers — already-playing sockets and warm reconnects alike — and a viewer
//! that then stops must release its share of preview demand.
//!
//! Its own test binary: the lifecycle census tracer in `webrtc_ws_lifecycle.rs`
//! observes EVERY `webrtc_preview` bin in the process, so running a second live
//! WebRTC session beside it would corrupt that ownership count.

#![cfg(feature = "webrtc")]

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
use tokio::io::AsyncReadExt;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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
    let frames = (0..60)
        .map(|index| {
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(5))
                .expect("encoded AU");
            let buffer = sample.buffer().unwrap();
            let data = buffer.map_readable().unwrap().as_slice().to_vec();
            AccessUnit::new(
                !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
                index * 33_333,
                data,
            )
        })
        .collect();
    pipeline.set_state(gst::State::Null).unwrap();
    frames
}

/// A leg whose live preview tap is omitted once `omitted` is set — the state the
/// engine publishes for an RK3588 session whose hardware preview was unavailable.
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

struct Fixture {
    server: Arc<PreviewServer>,
    addr: std::net::SocketAddr,
    tasks: tokio::task::JoinSet<()>,
    stop_producer: tokio::sync::oneshot::Sender<()>,
}

/// Given one real PreviewServer on the real `webrtc` media path with a 30 s
/// teardown debounce, so a re-dial stays on the warm leg for the whole test.
async fn fixture(leg: Arc<OmissibleLeg>) -> Fixture {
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
    let (stop_producer, mut stop) = tokio::sync::oneshot::channel();
    tasks.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let mut index = 0;
        loop {
            tokio::select! {
                _ = &mut stop => break,
                _ = tick.tick() => {
                    let _ = tx.send(PreviewEvent::Au(frames[index % frames.len()].clone()));
                    index += 1;
                }
            }
        }
    });
    Fixture {
        server,
        addr,
        tasks,
        stop_producer,
    }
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

/// Dial and wait for real RTP. Hold one actual connected notification across
/// the handoff so the established-viewer test always sees in-flight signaling.
async fn play_webrtc(addr: std::net::SocketAddr) -> (ClientSocket, serde_json::Value) {
    let mut ws = start_socket(addr).await;
    let peer = Answerer::new();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    let mut pending_connected = None;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                frame = ws.next() => {
                    let Message::Text(text) = frame.expect("server open").unwrap() else { continue };
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    match frame["type"].as_str().unwrap() {
                        "webrtc-offer" => peer.accept_offer_and_answer(frame["sdp"].as_str().unwrap()),
                        "webrtc-ice" => peer.add_remote_ice(
                            u32::try_from(frame["sdpMLineIndex"].as_u64().unwrap()).unwrap(),
                            frame["candidate"].as_str().unwrap(),
                        ),
                        "webrtc-connected" => { pending_connected.get_or_insert(frame); }
                        other => panic!("unexpected WebRTC frame: {other}: {frame}"),
                    }
                }
                _ = tick.tick() => {
                    while let Ok(signal) = peer.rx.try_recv() {
                        let frame = match signal {
                            AnswererSig::Answer(sdp) => serde_json::json!({"action":"webrtc-answer", "sdp":sdp}),
                            AnswererSig::LocalIce(mline, candidate) => serde_json::json!({
                                "action":"webrtc-ice", "sdpMLineIndex":mline, "candidate":candidate}),
                        };
                        ws.send(Message::text(frame.to_string())).await.unwrap();
                    }
                    if pending_connected.is_some() && peer.received.load(Ordering::Relaxed) >= 60 { break; }
                }
            }
        }
    })
    .await
    .expect("webrtc media deadline");
    drop(peer);
    (ws, pending_connected.expect("connected notification"))
}

async fn next_text_frame(ws: &mut ClientSocket) -> serde_json::Value {
    loop {
        match ws.next().await.expect("preview frame").unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            Message::Close(_) => panic!("preview socket closed before the typed failure"),
        }
    }
}

async fn assert_pipeline_failed(
    ws: &mut ClientSocket,
    mut pending_connected: Option<serde_json::Value>,
) {
    let established = pending_connected.is_some();
    let event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = match pending_connected.take() {
                Some(frame) => frame,
                None => next_text_frame(ws).await,
            };
            // Media and signaling arrive independently. Only an established
            // viewer can have ICE candidates or connected notifications queued.
            if established
                && matches!(
                    event["type"].as_str(),
                    Some("webrtc-ice" | "webrtc-connected")
                )
            {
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

async fn assert_pong(ws: &mut ClientSocket) {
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
                Message::Pong(reply) => {
                    assert_eq!(reply.as_ref(), payload);
                    break;
                }
                Message::Ping(_) => {}
                other => panic!("unexpected frame after typed failure: {other:?}"),
            }
        }
    })
    .await
    .expect("failed preview still answers control pings");
}

/// The documented explicit teardown: the server must close the socket and the
/// stopped viewer must stop counting as preview demand.
async fn assert_stop_releases(server: &PreviewServer, ws: &mut ClientSocket) {
    ws.send(Message::text(r#"{"action":"webrtc-stop"}"#))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the server must honour webrtc-stop after delivering the failure");
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.publisher().receiver_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a stopped failed viewer must release shared preview demand");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_live_preview_reports_failure_to_established_webrtc() {
    let leg = Arc::new(OmissibleLeg::default());
    let mut fx = fixture(Arc::clone(&leg)).await;
    let (mut ws, pending_connected) = play_webrtc(fx.addr).await;

    fx.stop_producer.send(()).unwrap();
    fx.tasks.join_next().await.unwrap().unwrap();
    leg.omitted.store(true, Ordering::Release);
    fx.server
        .publisher()
        .send(PreviewEvent::SourceFailed(
            PreviewSourceFailure::PipelineFailed,
        ))
        .expect("established viewer subscribed before omission");

    assert_pipeline_failed(&mut ws, Some(pending_connected)).await;
    assert_pong(&mut ws).await;
    assert_eq!(
        fx.server.publisher().receiver_count(),
        0,
        "the failed viewer must unsubscribe while the control socket is still open"
    );
    assert_stop_releases(&fx.server, &mut ws).await;
    fx.tasks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_live_preview_reports_failure_on_warm_webrtc_reconnect() {
    let leg = Arc::new(OmissibleLeg::default());
    let mut fx = fixture(Arc::clone(&leg)).await;
    let (mut ws, _) = play_webrtc(fx.addr).await;
    assert_stop_releases(&fx.server, &mut ws).await;
    drop(ws);

    fx.stop_producer.send(()).unwrap();
    fx.tasks.join_next().await.unwrap().unwrap();
    leg.omitted.store(true, Ordering::Release);
    let mut rejoin = start_socket(fx.addr).await;

    assert_pipeline_failed(&mut rejoin, None).await;
    assert_pong(&mut rejoin).await;
    assert_eq!(
        fx.server.publisher().receiver_count(),
        0,
        "a warm failure must not keep a media subscription"
    );
    assert_stop_releases(&fx.server, &mut rejoin).await;
    assert_eq!(
        leg.activations.load(Ordering::Relaxed),
        1,
        "warm rejoin must not rebuild the leg"
    );
    fx.tasks.shutdown().await;
}

#[tokio::test]
async fn failed_webrtc_control_socket_evicts_silent_viewer() {
    let leg = Arc::new(OmissibleLeg {
        omitted: AtomicBool::new(true),
        ..OmissibleLeg::default()
    });
    let server = Arc::new(
        PreviewServer::with_leg(320, 180, leg).with_timings(PreviewTimings {
            ping_interval: Duration::from_millis(20),
            pong_deadline: Duration::from_millis(80),
            ..PreviewTimings::default()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(server.serve(listener));

    let mut ws = start_socket(addr).await;
    assert_pipeline_failed(&mut ws, None).await;
    // Keep TCP open but bypass tungstenite, which would automatically pong.
    let MaybeTlsStream::Plain(mut tcp) = ws.into_inner() else {
        panic!("expected a plain TCP socket");
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut buf = [0; 256];
        while tcp.read(&mut buf).await.unwrap() != 0 {}
    })
    .await
    .expect("failed WebRTC socket must disconnect when the viewer stops answering");
    tasks.shutdown().await;
}
