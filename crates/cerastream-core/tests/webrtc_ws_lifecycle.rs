#![cfg(feature = "webrtc")]

#[path = "webrtc_lifecycle/census.rs"]
mod census;
#[path = "webrtc_lifecycle/peer.rs"]
mod peer;

use cerastream_core::preview::{AccessUnit, PreviewEvent, PreviewServer};
use futures_util::{SinkExt, StreamExt};
use gst::prelude::*;
use gstreamer as gst;
use peer::{Answerer, AnswererSig};
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;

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

async fn cycle(server: &PreviewServer, addr: std::net::SocketAddr, arm: Arm) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .unwrap();
    let answerer = match arm {
        Arm::Connected => Some(Answerer::new()),
        Arm::Unanswered => None,
    };
    ws.send(Message::text(r#"{"action":"start","tier":"webrtc"}"#))
        .await
        .unwrap();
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
    drop(ws);
    drop(answerer);
    assert_eq!(
        server.publisher().receiver_count(),
        0,
        "WS receivers released"
    );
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
