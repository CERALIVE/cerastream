use super::*;
use base64::Engine as _;
use cerastream_core::preview::{
    framing::decode_au_frame, AudioLevel, CodecConfig, PreviewEvent, PreviewServer,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

type Viewer = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, tier: &str) -> Viewer {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .unwrap();
    let start = json!({"action":"start","tier":tier,"input_id":"front"});
    ws.send(Message::text(start.to_string())).await.unwrap();
    ws
}

async fn decode(ws: &mut Viewer, tier: &str, expected: (u32, u32), initial: bool) -> Value {
    let mut config = None;
    let mut media = Vec::new();
    let mut frames = 0;
    while frames < 2 {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["tier"], tier, "{value}");
                assert!(config.is_none(), "duplicate configuration: {value}");
                if tier == "mse" {
                    media = base64::engine::general_purpose::STANDARD
                        .decode(value["init_segment"].as_str().unwrap())
                        .unwrap();
                } else {
                    assert_eq!(value["coded_width"], expected.0);
                    assert_eq!(value["coded_height"], expected.1);
                }
                config = Some(value);
            }
            Message::Binary(bytes) if config.is_some() => {
                if tier == "mse" {
                    media.extend_from_slice(&bytes);
                    frames += 1;
                } else {
                    let (key, _, au) = decode_au_frame(&bytes).unwrap();
                    assert!(frames != 0 || key, "delta before IDR");
                    // PreviewCanvas passes description to VideoDecoder and the
                    // chunk through unchanged. avcC selects length-prefixed AVC.
                    assert!(au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]));
                    assert!(
                        config.as_ref().unwrap()["description"]
                            .as_str()
                            .is_none_or(str::is_empty),
                        "AVC description selects length prefixes for an Annex-B chunk"
                    );
                    media.extend_from_slice(au);
                    frames += usize::from(key);
                }
            }
            Message::Binary(_) => assert!(!initial, "media before init"),
            _ => {}
        }
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), media).unwrap();
    let result = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_frames",
            "-show_entries",
            "frame=width,height,key_frame",
            "-of",
            "json",
        ])
        .arg(file.path())
        .output()
        .unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let decoded: Value = serde_json::from_slice(&result.stdout).unwrap();
    let pictures = decoded["frames"].as_array().unwrap();
    assert_eq!(pictures[0]["key_frame"], 1);
    for picture in pictures {
        assert_eq!(picture["width"], expected.0);
        assert_eq!(picture["height"], expected.1);
    }
    eprintln!(
        "{tier}: {} frames decoded at {expected:?}, one config, keyframe first",
        pictures.len()
    );
    config.unwrap()
}

async fn check_muxer_restart(ws: &mut Viewer, config: &Value, server: &PreviewServer) {
    let mut init = base64::engine::general_purpose::STANDARD
        .decode(config["init_segment"].as_str().unwrap())
        .unwrap();
    // Recreate a later muxer clock without waiting for a second boundary.
    for tag in [b"mvhd", b"tkhd", b"mdhd"] {
        let start = init.windows(4).position(|v| v == tag).unwrap() + 4;
        let width = if init[start] == 1 { 8 } else { 4 };
        init[start + 3 + width] ^= 1;
        init[start + 3 + 2 * width] ^= 1;
    }
    let tx = server.publisher();
    tx.send(PreviewEvent::Config(CodecConfig::Mse {
        mime: config["mime"].as_str().unwrap().into(),
        init_segment: init,
    }))
    .unwrap();
    tx.send(PreviewEvent::Level(AudioLevel::new(
        1,
        vec![-10.0],
        vec![-5.0],
    )))
    .unwrap();
    loop {
        if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
            let message: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(message["type"], "audio-level", "muxer timestamps reset MSE");
            break;
        }
    }
}

async fn fragment_time(ws: &mut Viewer) -> (u32, u64) {
    loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(_) => panic!("unexpected second configuration"),
            Message::Binary(bytes) => {
                let field = |tag: &[u8]| {
                    let at = bytes.windows(4).position(|v| v == tag).unwrap();
                    &bytes[at + 4..]
                };
                let sequence = u32::from_be_bytes(field(b"mfhd")[4..8].try_into().unwrap());
                let time = field(b"tfdt");
                let ticks = match time[0] {
                    0 => u64::from(u32::from_be_bytes(time[4..8].try_into().unwrap())),
                    1 => u64::from_be_bytes(time[4..12].try_into().unwrap()),
                    version => panic!("unexpected tfdt version {version}"),
                };
                return (sequence, ticks);
            }
            _ => {}
        }
    }
}

// A new muxer starts its fragment sequence at one. Drain any queued old
// fragments and check across that exact boundary, not just a receipt.
async fn check_continuity(ws: &mut Viewer, previous: &mut u64, action: &str) {
    let mut restarted = false;
    loop {
        let (sequence, time) = fragment_time(ws).await;
        assert!(
            time > *previous,
            "{action}: decode time regressed from {previous} to {time}"
        );
        *previous = time;
        restarted |= sequence == 1;
        if restarted && sequence >= 4 {
            return;
        }
    }
}

async fn exercise(tier: &str, idle: bool) {
    let fixture = Fixture::new();
    let engine = two_cameras(&fixture, "front", 10, true);
    // Keep the camera listed across the two idle opens.
    CAMERA.lock().as_mut().unwrap().row = None;
    CAMERA.lock().as_mut().unwrap().raw_caps =
        Some("video/x-raw,format=I420,width=1280,height=720,framerate=30/1".into());
    let camera = DiscoveredDevice {
        id: "front".into(),
        path: None,
        ..dual_codec_device()
    }
    .with_caps_entries(vec![CapsEntry::new("video/x-h264")
        .dims(1280, 720)
        .framerate("30/1")]);
    *engine.device_registry_guard() = registry_with(camera);
    let server = Arc::new(PreviewServer::from_leg(engine.preview_leg_control()));
    engine.set_preview_publisher(server.publisher());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(Arc::clone(&server).serve(listener));
    let mut params = start_params(None);
    params.pipeline = "generic_test_pattern".into();
    params.video_passthrough = Some(VideoPassthrough::Off);
    params.resolution = Some("1280x720".into());
    params.picture_shape = Some(cerastream_ipc::messages::PictureShape::Vertical);
    engine.start(params).await.unwrap();
    if idle {
        engine.stop(None).await.unwrap();
    }
    let mut ws = connect(addr, tier).await;
    decode(&mut ws, tier, (360, 640), true).await;
    if !idle {
        let change = serde_json::from_value(json!({"picture_shape":"widescreen"})).unwrap();
        engine.change_config(change).await.unwrap();
        let wide = decode(&mut ws, tier, (640, 360), false).await;
        if tier == "mse" {
            check_muxer_restart(&mut ws, &wide, &server).await;
            let mut previous = fragment_time(&mut ws).await.1;
            let same = serde_json::from_value(json!({"picture_shape":"widescreen"})).unwrap();
            engine.change_config(same).await.unwrap();
            check_continuity(&mut ws, &mut previous, "Apply").await;
            engine.stop(None).await.unwrap();
            check_continuity(&mut ws, &mut previous, "Stop to idle").await;
            let mut restart = start_params(None);
            restart.pipeline = "generic_test_pattern".into();
            restart.video_passthrough = Some(VideoPassthrough::Off);
            restart.resolution = Some("1280x720".into());
            restart.picture_shape = Some(cerastream_ipc::messages::PictureShape::Widescreen);
            engine.start(restart).await.unwrap();
            check_continuity(&mut ws, &mut previous, "restart").await;
        }
        engine.stop(None).await.unwrap();
        let mut warm = connect(addr, tier).await;
        decode(&mut warm, tier, (640, 360), true).await;
        warm.close(None).await.unwrap();
    }
    let requested = CAMERA.lock().as_ref().unwrap().request.clone().unwrap();
    assert_eq!(
        requested,
        "video/x-h264,width=1280,height=720"
            .parse::<gst::Caps>()
            .unwrap()
    );
    eprintln!("USB camera request: {requested}");
    ws.close(None).await.unwrap();
    engine.preview_leg_control().deactivate();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

async fn check(test: &str, tier: &str, idle: bool) {
    if in_own_process(&format!("preview_resize::{test}")) {
        tokio::time::timeout(Duration::from_secs(15), exercise(tier, idle))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webcodecs_resizes_without_reconnecting() {
    check("webcodecs_resizes_without_reconnecting", "webcodecs", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mse_resizes_without_reconnecting() {
    check("mse_resizes_without_reconnecting", "mse", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_usb_uses_camera_mode_after_vertical_stop() {
    check(
        "idle_usb_uses_camera_mode_after_vertical_stop",
        "webcodecs",
        true,
    )
    .await;
}
