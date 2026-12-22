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

use base64::Engine as _;
use cerastream_core::preview::framing::{decode_au_frame, AU_HEADER_LEN, FLAG_KEYFRAME};
use cerastream_core::preview::{
    preview_bind_port, AccessUnit, AudioLevel, CodecConfig, LegControl, LevelThrottle,
    PreviewActivation, PreviewEvent, PreviewServer, PreviewSourceFailure, PreviewTimings,
};
#[cfg(feature = "webrtc")]
use cerastream_testkit::skip;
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
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        self.net.fetch_add(1, Ordering::SeqCst);
        self.activations.fetch_add(1, Ordering::SeqCst);
        PreviewActivation::Active
    }
    fn deactivate(&self) {
        self.net.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Short timings so the tests exercise idle teardown without waiting on the
/// production 2 s debounce; the pong deadline stays generous so the read-only test
/// clients are never evicted mid-assertion.
fn fast_timings() -> PreviewTimings {
    PreviewTimings {
        ping_interval: Duration::from_millis(500),
        pong_deadline: Duration::from_secs(30),
        teardown_debounce: Duration::from_millis(50),
        init_deadline: Duration::from_secs(5),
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

#[tokio::test]
async fn preview_resize_rearms_keyframe_gate_only_for_a_changed_config() {
    let server = Arc::new(PreviewServer::new(640, 360));
    let tx = server.publisher();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let task = tokio::spawn(server.serve(listener));
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    ws.send(Message::text(r#"{"action":"start","tier":"webcodecs"}"#))
        .await
        .unwrap();
    assert!(matches!(
        recv_timeout(&mut ws).await,
        Some(Message::Ping(_))
    ));
    for (width, height) in [(640, 360), (360, 640)] {
        let config =
            CodecConfig::webcodecs_from_keyframe(&synthetic_keyframe(), width, height).unwrap();
        let delta = AccessUnit::new(false, 1, synthetic_delta());
        let key = AccessUnit::new(true, 2, synthetic_keyframe());
        tx.send(PreviewEvent::Config(config.clone())).unwrap();
        tx.send(PreviewEvent::Au(delta.clone())).unwrap();
        tx.send(PreviewEvent::Au(key.clone())).unwrap();
        tx.send(PreviewEvent::Config(config.clone())).unwrap();
        tx.send(PreviewEvent::Au(delta.clone())).unwrap();
        assert_eq!(
            recv_timeout(&mut ws).await,
            Some(Message::text(config.to_json()))
        );
        for expected in [key, delta] {
            let msg = recv_timeout(&mut ws).await.unwrap().into_data();
            assert_eq!(
                decode_au_frame(&msg),
                Some((expected.keyframe, expected.pts_us, expected.data.as_slice()))
            );
        }
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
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

            // MSE init segment, so an MSE consumer can be configured, followed by
            // a synthetic fMP4 media segment (`moof`+`mdat`) so it receives media.
            let _ = tx.send(PreviewEvent::Config(CodecConfig::Mse {
                mime: "video/mp4; codecs=\"avc1.640028\"".to_string(),
                init_segment: vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p'],
            }));
            let _ = tx.send(PreviewEvent::MseSegment(vec![
                0, 0, 0, 0x08, b'm', b'o', b'o', b'f', 0, 0, 0, 0x08, b'm', b'd', b'a', b't',
            ]));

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
    let server =
        Arc::new(PreviewServer::with_leg(640, 360, leg.clone()).with_timings(fast_timings()));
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

    // Give the server a moment to finish the debounced idle teardown after clients
    // dropped (fast_timings uses a 50 ms debounce, so 400 ms is ample).
    tokio::time::sleep(Duration::from_millis(400)).await;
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

/// Todo 15: byte-for-byte wire parity with CeraUI's `PreviewCanvas` parser. This
/// LOCKS the CURRENT framing (`preview/framing.rs`, `levels.rs`) against the
/// documented contract — the engine is the source of truth; a future frontend
/// wave adapts to THIS, so any drift here is a real regression.
///
/// WebCodecs tier:
///   * first text frame is `codec-config` with `codec` = `avc1.<PPCCLL>`,
///     base64 `description` decoding to an `avcC` record (configurationVersion
///     byte `0x01`), and `coded_width`/`coded_height`;
///   * binary access units are `[flags:u8][pts_us:i64 BE]` (9-byte header) +
///     payload, keyframe-first (the first AU's flag bit 0 is set);
///   * `audio-level` frames carry `rms_db`/`peak_db` arrays at ≤10 Hz.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_ws_byte_level_parity_with_previewcanvas() {
    let server = Arc::new(PreviewServer::with_leg(
        640,
        360,
        Arc::new(MockLeg::default()),
    ));
    spawn_producer(server.publisher());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    // --- WebCodecs tier --------------------------------------------------
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"webcodecs"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut config: Option<serde_json::Value> = None;
    let mut first_au: Option<Vec<u8>> = None;
    let mut level_ptss: Vec<i64> = Vec::new();
    let mut level_shape_ok = false;

    while config.is_none() || first_au.is_none() || level_ptss.len() < 3 {
        let Some(msg) = recv_timeout(&mut read).await else {
            break;
        };
        match msg {
            Message::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).expect("json");
                match value["type"].as_str() {
                    Some("codec-config") => config = Some(value),
                    Some("audio-level") => {
                        level_ptss.push(value["pts_us"].as_i64().expect("pts_us is i64"));
                        let rms = value["rms_db"].as_array().expect("rms_db array");
                        let peak = value["peak_db"].as_array().expect("peak_db array");
                        level_shape_ok = !rms.is_empty()
                            && rms.len() == peak.len()
                            && rms.iter().chain(peak).all(serde_json::Value::is_number);
                    }
                    _ => {}
                }
            }
            Message::Binary(bytes) => {
                // codec-config MUST arrive before any access unit.
                assert!(config.is_some(), "codec-config precedes any access unit");
                if first_au.is_none() {
                    first_au = Some(bytes.to_vec());
                }
            }
            _ => {}
        }
    }

    // codec-config byte-level contract.
    let config = config.expect("codec-config received");
    assert_eq!(config["type"], "codec-config");
    assert_eq!(config["tier"], "webcodecs");
    assert_eq!(config["coded_width"], 640);
    assert_eq!(config["coded_height"], 360);
    let codec = config["codec"].as_str().expect("codec string");
    assert!(
        codec.starts_with("avc1."),
        "WebCodecs codec is avc1.<PPCCLL>: {codec}"
    );
    let description = base64::engine::general_purpose::STANDARD
        .decode(config["description"].as_str().expect("description string"))
        .expect("description is base64");
    assert_eq!(
        description.first().copied(),
        Some(1),
        "description is an avcC record (configurationVersion byte 0x01)"
    );

    // Access-unit frame byte-level contract: [flags:u8][pts_us:i64 BE] + payload.
    let au = first_au.expect("received an access unit");
    assert!(
        au.len() > AU_HEADER_LEN,
        "AU frame carries a {AU_HEADER_LEN}-byte header plus payload"
    );
    assert_eq!(AU_HEADER_LEN, 9, "the header is exactly 9 bytes");
    assert_eq!(
        au[0] & FLAG_KEYFRAME,
        FLAG_KEYFRAME,
        "the first AU to a new consumer is keyframe-first (flag bit 0 set)"
    );
    let manual_pts = i64::from_be_bytes(au[1..9].try_into().unwrap());
    // decode_au_frame MUST agree with the manual big-endian parse — this pins the
    // exact header layout the browser reads.
    let (keyframe, pts, payload) = decode_au_frame(&au).expect("decode AU frame");
    assert!(keyframe, "first AU is a keyframe");
    assert_eq!(pts, manual_pts, "pts is a big-endian i64 at bytes[1..9]");
    assert_eq!(
        payload,
        &au[AU_HEADER_LEN..],
        "payload follows the 9-byte header"
    );

    // audio-level cadence + shape.
    assert!(level_shape_ok, "audio-level carries rms_db/peak_db arrays");
    let min_spacing = level_ptss
        .windows(2)
        .map(|w| w[1] - w[0])
        .min()
        .expect("at least two levels");
    assert!(
        min_spacing >= 100_000,
        "audio levels are <=10 Hz (min spacing {min_spacing} us)"
    );

    // --- MSE tier --------------------------------------------------------
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect mse");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"mse"}"#.to_string(),
        ))
        .await
        .expect("send mse start");

    let mut mse_config: Option<serde_json::Value> = None;
    let mut mse_segments = 0usize;
    while mse_config.is_none() || mse_segments < 2 {
        let Some(msg) = recv_timeout(&mut read).await else {
            break;
        };
        match msg {
            Message::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).expect("json");
                if value["type"] == "codec-config" {
                    mse_config = Some(value);
                }
            }
            Message::Binary(_) => {
                assert!(
                    mse_config.is_some(),
                    "MSE init segment (codec-config) precedes media segments"
                );
                mse_segments += 1;
            }
            _ => {}
        }
    }
    let mse_config = mse_config.expect("mse codec-config received");
    assert_eq!(mse_config["tier"], "mse");
    assert!(
        mse_config["mime"]
            .as_str()
            .expect("mime string")
            .contains("avc1"),
        "MSE mime names the avc1 codec"
    );
    base64::engine::general_purpose::STANDARD
        .decode(
            mse_config["init_segment"]
                .as_str()
                .expect("init_segment string"),
        )
        .expect("init_segment is base64");
    assert!(
        mse_segments >= 2,
        "fMP4 media segments follow the init segment"
    );
}

/// A build without the `webrtc` feature must SAY it cannot serve that tier.
///
/// It used to just close the socket. A bare close is indistinguishable from a
/// dropped connection, so `PreviewCanvas` ran its bounded reconnect loop against
/// a rung that can never come up — the operator saw "Reconnecting… (attempt 1)"
/// under a WEBRTC badge and no video, ever. `webrtc-failed` is the client's
/// ladder-descent trigger, so one typed frame lands it on WebCodecs/MSE instead.
#[cfg(not(feature = "webrtc"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_without_webrtc_says_so_instead_of_closing_in_silence() {
    let server = Arc::new(PreviewServer::new(640, 360));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"webrtc"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut frame = None;
    while let Some(msg) = recv_timeout(&mut read).await {
        if let Message::Text(text) = msg {
            frame = Some(serde_json::from_str::<serde_json::Value>(&text).expect("json"));
            break;
        }
    }
    let frame = frame.expect("a typed failure frame, not silence then close");
    assert_eq!(frame["type"], "webrtc-failed");
    assert_eq!(frame["reason"], "unsupported");
}

// Todo 15 (ADR-0006 §2/§9): the WebRTC tier over the preview WS. Gated behind the
// `webrtc` feature (real `webrtcbin`) and skips when the media path is absent.
#[cfg(feature = "webrtc")]
fn webrtc_media_path_available() -> bool {
    gstreamer::init().expect("gst init");
    [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "rtph264pay",
    ]
    .iter()
    .all(|element| gstreamer::ElementFactory::find(element).is_some())
}

#[cfg(feature = "webrtc")]
async fn next_frame_of_type<S>(read: &mut S, wanted: &str) -> Option<serde_json::Value>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(msg) = recv_timeout(read).await {
        if let Message::Text(text) = msg {
            let value: serde_json::Value = serde_json::from_str(&text).expect("json");
            if value["type"] == wanted {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(feature = "webrtc")]
async fn stop_webrtc_and_wait_close<S, R>(write: &mut S, read: &mut R)
where
    S: SinkExt<Message> + Unpin,
    R: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    if write
        .send(Message::text(r#"{"action":"webrtc-stop"}"#.to_string()))
        .await
        .is_err()
    {
        panic!("send webrtc-stop");
    }
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = read.next().await {
            if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                return;
            }
        }
    })
    .await;
    closed.expect("the server must finish this live WebRTC session before the test ends");
}

#[cfg(feature = "webrtc")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_start_frame_opens_session_and_emits_offer_frame() {
    if !webrtc_media_path_available() {
        skip!("webrtc_start_frame_opens_session_and_emits_offer_frame: media path absent");
        return;
    }

    let server = Arc::new(PreviewServer::new(640, 360));
    spawn_producer(server.publisher());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"webrtc"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let offer = next_frame_of_type(&mut read, "webrtc-offer")
        .await
        .expect("a webrtc-offer text frame");
    assert!(
        offer["session_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("rtc-")),
        "offer frame carries the authoritative session id: {offer}"
    );
    let sdp = offer["sdp"].as_str().expect("offer sdp string");
    assert!(
        sdp.contains("m=video"),
        "the WS offer frame carries a real webrtcbin SDP with a video m-line:\n{sdp}"
    );
    stop_webrtc_and_wait_close(&mut write, &mut read).await;
}

#[cfg(feature = "webrtc")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_cap_rejection_emits_preview_error_rejected_limit() {
    use cerastream_core::preview::StunConfig;

    if !webrtc_media_path_available() {
        skip!("webrtc_cap_rejection_emits_preview_error_rejected_limit: media path absent");
        return;
    }

    // A single-slot cap: the second concurrent WebRTC session is rejected.
    let server =
        Arc::new(PreviewServer::new(640, 360).with_remote_preview(1, StunConfig::disabled()));
    spawn_producer(server.publisher());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    // Connection one takes the only slot; await its offer so the slot is held.
    let (ws1, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect one");
    let (mut write1, mut read1) = ws1.split();
    write1
        .send(Message::text(
            r#"{"action":"start","tier":"webrtc"}"#.to_string(),
        ))
        .await
        .expect("send start one");
    let _offer = next_frame_of_type(&mut read1, "webrtc-offer")
        .await
        .expect("connection one opens and offers");

    // Connection two is over the cap: it must get preview-error:rejected-limit.
    let (ws2, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect two");
    let (mut write2, mut read2) = ws2.split();
    write2
        .send(Message::text(
            r#"{"action":"start","tier":"webrtc"}"#.to_string(),
        ))
        .await
        .expect("send start two");
    let rejected = next_frame_of_type(&mut read2, "preview-error")
        .await
        .expect("connection two is rejected");
    assert_eq!(
        rejected["reason"], "rejected-limit",
        "over-cap WebRTC session is rejected with the typed limit reason"
    );

    // Keep connection one alive to here so its slot stayed held during the check.
    stop_webrtc_and_wait_close(&mut write1, &mut read1).await;
}

/// A leg whose activation ALWAYS fails, counting attempts so a test can prove the
/// server re-attempts (and therefore re-reports) instead of latching the failure.
#[derive(Default)]
struct FailingLeg {
    attempts: AtomicUsize,
}

impl LegControl for FailingLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        PreviewActivation::Failed(PreviewSourceFailure::SourceUnavailable)
    }
    fn deactivate(&self) {}
}

/// A FAILED activation must not latch the leg "active". Otherwise the next dial —
/// the tier ladder's own descend re-dial, which lands well inside the teardown
/// debounce — skips activation and is served TOTAL SILENCE instead of the typed
/// failure, stranding the operator on "Connecting…" (the endless-Connecting case
/// the typed reasons exist to prevent).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_activation_is_reported_again_on_the_next_dial() {
    let leg = Arc::new(FailingLeg::default());
    let server = Arc::new(
        PreviewServer::with_leg(640, 360, Arc::clone(&leg) as Arc<dyn LegControl>)
            .with_timings(fast_timings()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    for dial in 1..=2 {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap_or_else(|e| panic!("dial {dial} connects: {e}"));
        let (mut write, mut read) = ws.split();
        write
            .send(Message::text(
                r#"{"action":"start","tier":"mse","input_id":"hdmi"}"#.to_string(),
            ))
            .await
            .unwrap_or_else(|e| panic!("dial {dial} sends start: {e}"));

        let mut text = None;
        for _ in 0..4 {
            match recv_timeout(&mut read).await {
                Some(Message::Text(t)) => {
                    text = Some(t.to_string());
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        let text = text
            .unwrap_or_else(|| panic!("dial {dial} must receive the typed failure, not silence"));
        let json: serde_json::Value = serde_json::from_str(&text).expect("failure frame is json");
        assert_eq!(json["type"], "preview-error", "dial {dial} frame type");
        assert_eq!(json["reason"], "source-unavailable", "dial {dial} reason");
    }

    assert_eq!(
        leg.attempts.load(Ordering::SeqCst),
        2,
        "a failed activation must be re-attempted on the next dial, never latched"
    );
}

/// A production-shaped MSE producer: the fMP4 **init segment is published exactly
/// once**, at leg start, then only media segments — which is what the real
/// `mp4mux` sidecar (`preview/idle.rs`) does.
///
/// [`spawn_producer`] above republishes the init segment on every iteration, and
/// that is precisely why this defect survived review: a late joiner there is
/// re-configured within 2 ms, so the tests could never observe a consumer that
/// misses it.
#[derive(Default)]
struct ProduceOnceConfigLeg {
    tx: std::sync::OnceLock<broadcast::Sender<PreviewEvent>>,
    activations: AtomicUsize,
    running: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LegControl for ProduceOnceConfigLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        self.activations.fetch_add(1, Ordering::SeqCst);
        let tx = self.tx.get().expect("publisher wired").clone();
        let handle = tokio::spawn(async move {
            let _ = tx.send(PreviewEvent::Config(CodecConfig::Mse {
                mime: "video/mp4; codecs=\"avc1.640028\"".to_string(),
                init_segment: vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p'],
            }));
            loop {
                let _ = tx.send(PreviewEvent::MseSegment(vec![
                    0, 0, 0, 0x08, b'm', b'o', b'o', b'f', 0, 0, 0, 0x08, b'm', b'd', b'a', b't',
                ]));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let previous = self.running.lock().expect("running").replace(handle);
        if let Some(previous) = previous {
            previous.abort();
        }
        PreviewActivation::Active
    }

    fn deactivate(&self) {
        let handle = self.running.lock().expect("running").take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

/// Connect one MSE client, hold it for `hold`, and report what it received.
async fn mse_dial(addr: std::net::SocketAddr, hold: Duration) -> (bool, usize) {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"mse","input_id":"/dev/video1"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut config_seen = false;
    let mut segments = 0usize;
    let deadline = tokio::time::Instant::now() + hold;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), read.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: serde_json::Value = serde_json::from_str(&t).expect("json");
                if v["type"] == "codec-config" {
                    config_seen = true;
                }
            }
            Ok(Some(Ok(Message::Binary(_)))) => segments += 1,
            Ok(None) | Err(_) => continue,
            _ => {}
        }
    }
    (config_seen, segments)
}

/// A consumer that joins a leg ALREADY RUNNING must still be opened.
///
/// `broadcast` never replays to a late subscriber, and a real leg publishes its
/// decoder init exactly once. The MSE tier has no keyframe-derived recovery path
/// (unlike WebCodecs), so before the server cached and replayed the config, this
/// consumer received the init segment never, dropped every media segment, and the
/// viewer hung on "Connecting…" with no error frame to descend on.
///
/// This is the stop→start cycle an operator actually performs: the re-dial lands
/// INSIDE the idle-teardown debounce, so the leg is deliberately kept warm and
/// `activate` is skipped — the exact path that produced no config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_joining_a_warm_leg_is_still_sent_the_codec_config() {
    let leg = Arc::new(ProduceOnceConfigLeg::default());
    let server = Arc::new(PreviewServer::with_leg(640, 360, leg.clone()).with_timings(
        PreviewTimings {
            ping_interval: Duration::from_millis(500),
            pong_deadline: Duration::from_secs(30),
            // Long enough that the re-dial below is guaranteed to land inside it.
            teardown_debounce: Duration::from_secs(30),
            init_deadline: Duration::from_secs(5),
        },
    ));
    leg.tx.set(server.publisher()).expect("wire publisher once");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (first_config, first_segments) = mse_dial(addr, Duration::from_millis(600)).await;
    assert!(first_config, "the activating consumer receives the config");
    assert!(first_segments > 0, "the activating consumer receives media");

    // Re-dial well inside the debounce: the leg is still warm and is NOT
    // re-activated, so no second config is published for this consumer to catch.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (warm_config, warm_segments) = mse_dial(addr, Duration::from_millis(600)).await;

    assert_eq!(
        leg.activations.load(Ordering::SeqCst),
        1,
        "the warm re-dial must reuse the leg, not re-activate it — otherwise this \
         test proves nothing about the late-joiner path"
    );
    assert!(
        warm_config,
        "a consumer joining the warm leg received NO codec-config — every media \
         segment is dropped and the viewer hangs on Connecting…"
    );
    assert!(
        warm_segments > 0,
        "a consumer joining the warm leg received no media segments"
    );
}

/// The ACTIVE-SESSION publisher: a live stream's program tap feeding a sidecar
/// `mp4mux` that emits `ftyp`+`moov` exactly ONCE per session. Activation only
/// re-opens the valve in front of a producer that never stops, so no second init
/// is ever published.
///
/// [`ProduceOnceConfigLeg`] above cannot model this: there the producer is
/// (re)STARTED by the activation, so every activation republishes an init. That
/// is precisely why the warm-rejoin fix left this path broken — on the board,
/// every MSE dial after the first one of a stream session received zero bytes.
#[derive(Default)]
struct SessionPublisherLeg {
    tx: std::sync::OnceLock<broadcast::Sender<PreviewEvent>>,
    published_init: std::sync::Mutex<Option<CodecConfig>>,
    activations: AtomicUsize,
    pump: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SessionPublisherLeg {
    fn session_init() -> CodecConfig {
        CodecConfig::Mse {
            mime: "video/mp4; codecs=\"avc1.640028\"".to_string(),
            init_segment: vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p'],
        }
    }

    fn pump_segments(&self, tx: broadcast::Sender<PreviewEvent>) {
        let handle = tokio::spawn(async move {
            loop {
                let _ = tx.send(PreviewEvent::MseSegment(vec![
                    0, 0, 0, 0x08, b'm', b'o', b'o', b'f', 0, 0, 0, 0x08, b'm', b'd', b'a', b't',
                ]));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let previous = self.pump.lock().expect("pump").replace(handle);
        if let Some(previous) = previous {
            previous.abort();
        }
    }
}

impl LegControl for SessionPublisherLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        self.activations.fetch_add(1, Ordering::SeqCst);
        let tx = self.tx.get().expect("publisher wired").clone();
        let already_published = self.published_init.lock().expect("init slot").clone();
        if already_published.is_none() {
            // First frames reach the muxer: it emits its one init onto the bus.
            *self.published_init.lock().expect("init slot") = Some(Self::session_init());
            let _ = tx.send(PreviewEvent::Config(Self::session_init()));
        }
        self.pump_segments(tx);
        PreviewActivation::Resumed(already_published)
    }

    fn deactivate(&self) {
        // A valve close, NOT a teardown: the session's muxer keeps its `moov`.
        let handle = self.pump.lock().expect("pump").take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

/// A dial into an ALREADY-STREAMING session must be replayed the init segment its
/// publisher already sent.
///
/// The sidecar `mp4mux` emits `ftyp`+`moov` once per session, so only the FIRST
/// dial of that session ever sees one on the bus. Every later dial re-activates a
/// publisher that stays silent on the control channel — and the server clears its
/// per-tier cache on activation, because for the IDLE leg (rebuilt on every
/// activation) a retained init would describe a pipeline that no longer exists.
///
/// Measured on a Rock 5B+ against a live stream, before this fix: dial 1 delivered
/// 39 fMP4 fragments / 1 516 517 B; dials 2 and 3 delivered 0 frames, 0 control
/// frames and no error, for 8 s each, while WebCodecs on the same warm leg kept
/// delivering 199 access units.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_into_an_active_session_is_replayed_the_init_its_publisher_already_sent() {
    let leg = Arc::new(SessionPublisherLeg::default());
    let server =
        Arc::new(PreviewServer::with_leg(640, 360, leg.clone()).with_timings(fast_timings()));
    leg.tx.set(server.publisher()).expect("wire publisher once");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (first_config, first_segments) = mse_dial(addr, Duration::from_millis(600)).await;
    assert!(first_config, "the session's first dial receives the init");
    assert!(
        first_segments > 0,
        "the session's first dial receives media"
    );

    // Past the teardown debounce, so the next dial genuinely RE-ACTIVATES — the
    // board sequence: a viewer leaves, a later one arrives, the stream never stops.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (second_config, second_segments) = mse_dial(addr, Duration::from_millis(600)).await;

    assert!(
        leg.activations.load(Ordering::SeqCst) >= 2,
        "the second dial must re-activate the leg (past the debounce), or this test \
         proves nothing about the active-session publisher path"
    );
    assert!(
        second_config,
        "a dial into an ACTIVE session received NO init segment — its `mp4mux` sent \
         `ftyp`+`moov` once, at session start, so every fMP4 fragment is dropped and \
         the viewer hangs on Connecting… for the rest of the stream"
    );
    assert!(
        second_segments > 0,
        "a dial into an ACTIVE session received no media segments"
    );
}

/// A leg that activates cleanly but whose publisher never emits a decoder init —
/// a muxer that reached PLAYING and produced media boxes but no `moov`.
#[derive(Default)]
struct NoInitLeg {
    tx: std::sync::OnceLock<broadcast::Sender<PreviewEvent>>,
    pump: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LegControl for NoInitLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        let tx = self.tx.get().expect("publisher wired").clone();
        let handle = tokio::spawn(async move {
            loop {
                let _ = tx.send(PreviewEvent::MseSegment(vec![
                    0, 0, 0, 0x08, b'm', b'o', b'o', b'f', 0, 0, 0, 0x08, b'm', b'd', b'a', b't',
                ]));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let previous = self.pump.lock().expect("pump").replace(handle);
        if let Some(previous) = previous {
            previous.abort();
        }
        PreviewActivation::Active
    }

    fn deactivate(&self) {
        let handle = self.pump.lock().expect("pump").take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

/// A tier that cannot be initialised must SAY SO. Never silence.
///
/// An MSE consumer whose init never arrives renders nothing for as long as it
/// stays connected. Before this, the socket stayed open and completely quiet, so
/// the client had no event to descend the tier ladder on and the operator sat on
/// "Connecting…" indefinitely — the one preview outcome `docs/agents/anti-patterns.md` forbids.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tier_whose_init_never_arrives_is_told_so_instead_of_being_left_silent() {
    let leg = Arc::new(NoInitLeg::default());
    let server = Arc::new(PreviewServer::with_leg(640, 360, leg.clone()).with_timings(
        PreviewTimings {
            ping_interval: Duration::from_millis(500),
            pong_deadline: Duration::from_secs(30),
            teardown_debounce: Duration::from_millis(50),
            init_deadline: Duration::from_millis(300),
        },
    ));
    leg.tx.set(server.publisher()).expect("wire publisher once");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(Arc::clone(&server).serve(listener));

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(
            r#"{"action":"start","tier":"mse","input_id":"/dev/video0"}"#.to_string(),
        ))
        .await
        .expect("send start");

    let mut reported = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && reported.is_none() {
        if let Ok(Some(Ok(Message::Text(t)))) =
            tokio::time::timeout(Duration::from_millis(200), read.next()).await
        {
            reported = Some(t.to_string());
        }
    }

    let text = reported.expect(
        "a tier that never received its decoder init was left SILENT — the client has \
         nothing to descend the ladder on and the operator waits on Connecting… forever",
    );
    let json: serde_json::Value = serde_json::from_str(&text).expect("frame is json");
    assert_eq!(json["type"], "preview-error", "frame type");
    assert_eq!(json["reason"], "pipeline-failed", "typed reason");
}
