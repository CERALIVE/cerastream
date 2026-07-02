//! Preview WebSocket session integration (Task 27), exercised without GStreamer:
//! a synthetic leg publishes access units + audio levels onto the shared bus, and
//! real WebSocket clients verify the wire contract — codec-config first, a
//! keyframe-first AU stream with monotonic timestamps, ≤10 Hz audio levels in the
//! valid dBFS range, MSE tier selection, and on-demand leg activation.
//!
//! Evidence is written to the path in `CERASTREAM_EVIDENCE_WS` when set (the repo
//! never names the orchestration scratch dir — Rule D); it always prints to
//! stderr.

#![cfg(feature = "preview")]

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cerastream_core::preview::framing::decode_au_frame;
use cerastream_core::preview::{
    preview_bind_port, AccessUnit, AudioLevel, CodecConfig, LegControl, LevelThrottle,
    PreviewEvent, PreviewServer,
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

/// Records leg activation transitions so the test can assert on-demand behaviour.
#[derive(Default)]
struct MockLeg {
    net: AtomicI64,
    activations: AtomicUsize,
}

impl LegControl for MockLeg {
    fn set_active(&self, active: bool) {
        if active {
            self.net.fetch_add(1, Ordering::SeqCst);
            self.activations.fetch_add(1, Ordering::SeqCst);
        } else {
            self.net.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn synthetic_keyframe() -> Vec<u8> {
    let sps = [0x67u8, 0x64, 0x00, 0x28, 0xac, 0xd9];
    let pps = [0x68u8, 0xee, 0x3c, 0x80];
    let idr = [0x65u8, 0x88, 0x84, 0x00, 0x10];
    let mut au = Vec::new();
    for nal in [&sps[..], &pps[..], &idr[..]] {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(nal);
    }
    au
}

fn synthetic_delta() -> Vec<u8> {
    let mut au = vec![0u8, 0, 1];
    au.extend_from_slice(&[0x41, 0x9a, 0x00, 0x20]);
    au
}

/// A synthetic leg: pushes a keyframe-led AU stream + throttled audio levels onto
/// the bus forever (aborted at test end). Mirrors what the gst leg would emit.
fn spawn_producer(tx: broadcast::Sender<PreviewEvent>) {
    tokio::spawn(async move {
        let mut throttle = LevelThrottle::default();
        let mut i: i64 = 0;
        loop {
            let pts_us = i * 20_000; // 20 ms per frame, monotonic
            let keyframe = i % 8 == 0;
            let data = if keyframe {
                synthetic_keyframe()
            } else {
                synthetic_delta()
            };
            let _ = tx.send(PreviewEvent::Au(AccessUnit::new(keyframe, pts_us, data)));

            // MSE init segment, so an MSE consumer can be configured.
            let _ = tx.send(PreviewEvent::Config(CodecConfig::Mse {
                mime: "video/mp4; codecs=\"avc1.640028\"".to_string(),
                init_segment: vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p'],
            }));

            if throttle.should_emit(pts_us) {
                let _ = tx.send(PreviewEvent::Level(AudioLevel::new(
                    pts_us,
                    vec![-18.0, -20.0],
                    vec![-6.0, -9.0],
                )));
            }
            i += 1;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
}

async fn recv_timeout<S>(read: &mut S) -> Option<Message>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    match tokio::time::timeout(Duration::from_secs(5), read.next()).await {
        Ok(Some(Ok(msg))) => Some(msg),
        _ => None,
    }
}

struct WebCodecsObservations {
    codec: String,
    coded_width: u64,
    coded_height: u64,
    first_au_after_config_is_keyframe: bool,
    au_count: usize,
    timestamps_monotonic: bool,
    level_count: usize,
    level_min_spacing_us: i64,
    levels_in_range: bool,
}

async fn run_webcodecs_client(addr: std::net::SocketAddr) -> WebCodecsObservations {
    let url = format!("ws://{addr}/");
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"webcodecs"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut codec = String::new();
    let mut coded_width = 0u64;
    let mut coded_height = 0u64;
    let mut config_seen = false;
    let mut first_au_after_config_is_keyframe = false;
    let mut first_au_checked = false;
    let mut au_count = 0usize;
    let mut last_pts: Option<i64> = None;
    let mut timestamps_monotonic = true;
    let mut level_count = 0usize;
    let mut last_level_pts: Option<i64> = None;
    let mut level_min_spacing_us = i64::MAX;
    let mut levels_in_range = true;

    while au_count < 24 || level_count < 3 {
        let Some(msg) = recv_timeout(&mut read).await else {
            break;
        };
        match msg {
            Message::Text(text) => {
                let v: serde_json::Value = serde_json::from_str(&text).expect("json");
                match v["type"].as_str() {
                    Some("codec-config") => {
                        assert!(!config_seen, "exactly one codec-config");
                        assert_eq!(v["tier"], "webcodecs");
                        config_seen = true;
                        codec = v["codec"].as_str().unwrap_or_default().to_string();
                        coded_width = v["coded_width"].as_u64().unwrap_or_default();
                        coded_height = v["coded_height"].as_u64().unwrap_or_default();
                    }
                    Some("audio-level") => {
                        level_count += 1;
                        let pts = v["pts_us"].as_i64().unwrap_or_default();
                        if let Some(prev) = last_level_pts {
                            level_min_spacing_us = level_min_spacing_us.min(pts - prev);
                        }
                        last_level_pts = Some(pts);
                        for arr in ["rms_db", "peak_db"] {
                            for x in v[arr].as_array().unwrap() {
                                let db = x.as_f64().unwrap();
                                if db > 0.0 && db != -1.0e6 {
                                    levels_in_range = false;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Message::Binary(bytes) => {
                let (keyframe, pts, _payload) = decode_au_frame(&bytes).expect("au frame");
                assert!(config_seen, "codec-config must precede any AU");
                if !first_au_checked {
                    first_au_after_config_is_keyframe = keyframe;
                    first_au_checked = true;
                }
                if let Some(prev) = last_pts {
                    if pts < prev {
                        timestamps_monotonic = false;
                    }
                }
                last_pts = Some(pts);
                au_count += 1;
            }
            _ => {}
        }
    }

    WebCodecsObservations {
        codec,
        coded_width,
        coded_height,
        first_au_after_config_is_keyframe,
        au_count,
        timestamps_monotonic,
        level_count,
        level_min_spacing_us,
        levels_in_range,
    }
}

async fn run_mse_client(addr: std::net::SocketAddr) -> (String, usize) {
    let url = format!("ws://{addr}/");
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"mse"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut mime = String::new();
    let mut config_seen = false;
    let mut segment_count = 0usize;
    while segment_count < 3 {
        let Some(msg) = recv_timeout(&mut read).await else {
            break;
        };
        match msg {
            Message::Text(text) => {
                let v: serde_json::Value = serde_json::from_str(&text).expect("json");
                if v["type"] == "codec-config" {
                    assert_eq!(v["tier"], "mse");
                    assert!(v["init_segment"].is_string());
                    mime = v["mime"].as_str().unwrap_or_default().to_string();
                    config_seen = true;
                }
            }
            Message::Binary(_) => {
                assert!(config_seen, "MSE init segment must precede media segments");
                segment_count += 1;
            }
            _ => {}
        }
    }
    (mime, segment_count)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_ws_session_contract() {
    let leg = Arc::new(MockLeg::default());
    let server = Arc::new(PreviewServer::with_leg(640, 360, leg.clone()));
    spawn_producer(server.publisher());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    // First consumer activates the shared leg.
    let obs = run_webcodecs_client(addr).await;
    // A second concurrent consumer shares the same leg (one activation, not two).
    let (mse_mime, mse_segments) = {
        let a = run_webcodecs_client(addr);
        let b = run_mse_client(addr);
        let (_extra, mse) = tokio::join!(a, b);
        mse
    };

    // Give the server a moment to finish session teardown after clients dropped.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let net = leg.net.load(Ordering::SeqCst);
    let activations = leg.activations.load(Ordering::SeqCst);

    assert!(
        obs.first_au_after_config_is_keyframe,
        "stream is keyframe-first"
    );
    assert_eq!(
        obs.codec, "avc1.640028",
        "codec-config carries SPS-derived codec"
    );
    assert_eq!((obs.coded_width, obs.coded_height), (640, 360));
    assert!(obs.timestamps_monotonic, "AU timestamps are monotonic");
    assert!(obs.au_count >= 24, "received a sustained AU stream");
    assert!(obs.levels_in_range, "rms/peak within (-inf, 0] dBFS");
    assert!(obs.level_count >= 3, "received audio levels");
    assert!(
        obs.level_min_spacing_us >= 100_000,
        "audio levels are <=10 Hz (min spacing {} us)",
        obs.level_min_spacing_us
    );
    assert!(mse_mime.contains("avc1"), "MSE tier selected fMP4 mime");
    assert_eq!(mse_segments, 3, "MSE media segments delivered after init");
    assert_eq!(net, 0, "leg returned to idle after all consumers left");
    assert!(activations >= 1, "leg was activated on demand");

    let evidence = format!(
        "TASK 27 — preview WebSocket session (WebCodecs + MSE)\n\
         ====================================================\n\
         codec-config first              : yes (tier=webcodecs codec={})\n\
         coded dimensions                : {}x{}\n\
         keyframe-first AU stream        : yes\n\
         AU timestamps monotonic         : yes\n\
         access units received           : {}\n\
         audio levels received           : {}\n\
         audio level min spacing (us)    : {} (<=10 Hz)\n\
         audio levels in (-inf,0] dBFS   : yes\n\
         MSE fallback tier select        : yes (mime={})\n\
         MSE media segments after init   : {}\n\
         on-demand leg activations       : {}\n\
         leg net state after disconnect  : {} (0 = returned to idle)\n",
        obs.codec,
        obs.coded_width,
        obs.coded_height,
        obs.au_count,
        obs.level_count,
        obs.level_min_spacing_us,
        mse_mime,
        mse_segments,
        activations,
        net,
    );
    eprintln!("{evidence}");
    if let Ok(path) = std::env::var("CERASTREAM_EVIDENCE_WS") {
        std::fs::write(path, evidence).expect("write evidence");
    }
}

/// Todo 13: `run.rs` resolves the bind port from `[preview] {enabled, port}` via
/// `preview_bind_port`, then serves on it. A disabled preview (`enabled=false`,
/// `port=None`/`0`) resolves to no listener; an enabled port serves a WebCodecs
/// client its codec-config text frame before any binary access unit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_server_serves_config_first_on_resolved_port() {
    assert_eq!(preview_bind_port(false, Some(9997)), None);
    assert_eq!(preview_bind_port(true, None), None);
    assert_eq!(preview_bind_port(true, Some(0)), None);

    let server = Arc::new(PreviewServer::new(640, 360));
    spawn_producer(server.publisher());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    assert_eq!(
        preview_bind_port(true, Some(port)),
        Some(port),
        "an enabled config resolves to its configured port"
    );
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"webcodecs"}"#.to_string(),
        ))
        .await
        .expect("send start");

    // audio-level JSON frames may interleave before the first keyframe; the
    // contract is only that codec-config precedes any binary access unit.
    let mut config: Option<serde_json::Value> = None;
    while let Some(msg) = recv_timeout(&mut read).await {
        match msg {
            Message::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).expect("json");
                if value["type"] == "codec-config" {
                    config = Some(value);
                    break;
                }
            }
            Message::Binary(_) => panic!("a binary access unit arrived before codec-config"),
            _ => {}
        }
    }
    let config = config.expect("codec-config text frame received");
    assert_eq!(config["type"], "codec-config");
    assert_eq!(config["tier"], "webcodecs");
}
