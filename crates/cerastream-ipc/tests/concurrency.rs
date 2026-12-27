//! Live-socket integration tests for the control server (ADR-0002 §6).
//!
//! These drive a real `UnixListener`/`UnixStream` pair: handshake, multi-client
//! event fan-out, mid-stream client disconnect, and the recoverable-vs-fatal line
//! handling (a malformed line keeps the connection; an oversized line drops it).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::time::timeout;

use cerastream_ipc::bus::{EventBus, DEFAULT_BUS_CAPACITY};
use cerastream_ipc::constants::{ENGINE_FEATURES, PREVIEW_SOCKET_PATH};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{AuthorityView, Event};
use cerastream_ipc::messages::{
    AppliedBitrate, BitrateRangeCaps, EncoderCaps, EventTopic, GetCapabilitiesResult,
    ListDevicesParams, ListDevicesResult, PlatformCaps, PreviewSessionParams, PreviewSessionResult,
    PreviewTier, PreviewTransport, ReloadConfigParams, ReloadConfigResult, SetBitrateParams,
    SetBitrateResult, SetMeterTargetsParams, SetMeterTargetsResult, StartParams, StartResult,
    StopParams, StopResult, StreamState, SwitchAudioParams, SwitchAudioResult, SwitchInputParams,
    SwitchInputResult,
};
use cerastream_ipc::server::{bind_at, IpcServer};

/// Minimal engine for socket tests: canned successes; `set-bitrate` echoes its input.
struct NoopEngine;

#[async_trait]
impl EngineControl for NoopEngine {
    async fn start(&self, _p: StartParams) -> Result<StartResult, EngineError> {
        Ok(StartResult {
            locked_size: None,
            session_id: "sess-1".into(),
            state: StreamState::Starting,
            session_audio: Default::default(),
        })
    }
    async fn stop(&self, _p: Option<StopParams>) -> Result<StopResult, EngineError> {
        Ok(StopResult {
            attempt_id: None,
            outcome: None,
            state: StreamState::Idle,
        })
    }
    async fn reload_config(
        &self,
        p: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        Ok(ReloadConfigResult {
            live: None,
            applied: p,
            bitrate_control: None,
            reason: None,
            applies: None,
        })
    }
    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        Ok(SetBitrateResult {
            applied: AppliedBitrate {
                max_bitrate: p.max_bitrate,
            },
            bitrate_control: None,
            reason: None,
        })
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        Ok(SwitchInputResult {
            active_input: p.input_id,
            mode: p.mode,
        })
    }
    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        Ok(SwitchAudioResult {
            active_audio_input: p.audio_input_id,
            mode: p.mode.unwrap_or_default(),
            bound_device: None,
        })
    }
    async fn list_devices(
        &self,
        _p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        Ok(ListDevicesResult { devices: vec![] })
    }
    async fn preview_session(
        &self,
        _p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        Ok(PreviewSessionResult {
            session_id: "sess-1".into(),
            tier: PreviewTier::Webcodecs,
            transport: PreviewTransport::UdsBinary {
                socket: PREVIEW_SOCKET_PATH.into(),
            },
        })
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        Ok(GetCapabilitiesResult {
            prepare_handle: None,
            audio_mix: None,
            platform: PlatformCaps {
                supports_h265: false,
                hardware_accelerated: false,
                max_resolution: "1920x1080".into(),
                hardware_kind: None,
                source: None,
                converter: None,
            },
            encoder: EncoderCaps {
                default_codec: None,
                codecs: vec!["h264".into()],
                bitrate_range: BitrateRangeCaps {
                    min: 500,
                    max: 6000,
                    unit: "kbps".into(),
                },
            },
            encoders: vec![],
            sources: vec![],
            audio_live_switch: Some(true),
            audio_backends: None,
            latency_range: None,
            fec_capable: None,
            supported_profiles: None,
            profile_catalog_version: None,
            preview: None,
            network_embedded_audio: None,
            features: Some(ENGINE_FEATURES.into_iter().map(String::from).collect()),
            pixel_paths: None,
        })
    }
}

fn unique_socket_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "cerastream-ipc-test-{}-{n}-{nanos}.sock",
        std::process::id()
    ))
}

/// Spawn a server bound at a fresh socket; returns the path and a bus handle for
/// publishing events into the running server.
fn spawn_server() -> (PathBuf, EventBus) {
    let path = unique_socket_path();
    let server = IpcServer::with_default_handshake(Arc::new(NoopEngine));
    let bus = server.event_bus();
    let listener = bind_at(&path).expect("bind control socket");
    tokio::spawn(server.serve(listener));
    (path, bus)
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Client {
    async fn connect(path: &PathBuf) -> Self {
        let stream = UnixStream::connect(path).await.expect("connect");
        let (r, w) = stream.into_split();
        Self {
            reader: BufReader::new(r),
            writer: w,
        }
    }

    async fn send(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    /// Send a raw (possibly malformed) line verbatim.
    async fn send_raw(&mut self, raw: &str) {
        self.writer.write_all(raw.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        let n = timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
            .await
            .expect("recv timed out")
            .expect("read");
        if n == 0 {
            return None;
        }
        Some(serde_json::from_str(line.trim_end()).expect("parse response"))
    }

    async fn hello(&mut self) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "hello",
            "params": { "protocol": "cerastream-ipc/1", "client": "itest/1" }
        }))
        .await;
        self.recv().await.expect("hello response")
    }

    async fn subscribe(&mut self) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "subscribe-events", "params": {}
        }))
        .await;
        self.recv().await.expect("subscribe response")
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.recv().await.expect("response")
    }
}

fn error_event(reason: String) -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some(reason),
        selected: false,
        capture_cause: None,
    }
}

/// An older socket, legacy or snapshot, keeps every frame base queued for it:
/// its ring holds only today's events, so an authority-only frame published while
/// it is stalled cannot evict its oldest lifecycle edge.
#[tokio::test]
async fn authority_only_frames_cannot_evict_a_stalled_older_subscriber_edge() {
    for snapshot in [false, true] {
        let (path, bus) = spawn_server();
        bus.initialize_lifecycle();
        let mut client = Client::connect(&path).await;
        client.hello().await;
        let params = json!({"topics": ["status", "error"], "snapshot": snapshot});
        let subscribed = client.call(2, "subscribe-events", params).await;
        assert!(subscribed.get("result").is_some(), "{subscribed}");
        if snapshot {
            assert_eq!(client.recv().await.unwrap()["params"]["snapshot"], true);
        }
        // One frame larger than the socket buffer parks the server's writer on it.
        bus.publish(error_event("x".repeat(512 * 1024)));
        assert!(!timeout(Duration::from_secs(5), client.reader.fill_buf())
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        // The ring is now exactly full of base events, the oldest a lifecycle edge.
        bus.publish_lifecycle(Event::status(StreamState::Starting, false, None), None);
        for _ in 1..DEFAULT_BUS_CAPACITY {
            bus.publish(error_event("fill".into()));
        }
        let changed = AuthorityView {
            stream_id: None,
            vacant: false,
            capture_transition_active: false,
            stop_cause: None,
            last_end: None,
        };
        assert!(bus.publish_authority(changed, None).is_some());

        assert_eq!(client.recv().await.unwrap()["params"]["type"], "error");
        let edge = client.recv().await.unwrap();
        assert_eq!(
            edge["params"]["state"], "starting",
            "snapshot={snapshot}: the queued edge was evicted: {edge}"
        );
        for _ in 1..DEFAULT_BUS_CAPACITY {
            assert_eq!(client.recv().await.unwrap()["params"]["reason"], "fill");
        }
    }
}

/// The first status subscription fixes the whole mode, authority included: one
/// socket never switches between the two sequence spaces.
#[tokio::test]
async fn a_socket_keeps_its_first_full_status_mode() {
    let authority = json!({"topics": ["status"], "snapshot": true, "authority": true});
    let snapshot = json!({"topics": ["status"], "snapshot": true});
    for (first, second) in [(&authority, &snapshot), (&snapshot, &authority)] {
        let (path, bus) = spawn_server();
        bus.initialize_lifecycle();
        let mut client = Client::connect(&path).await;
        client.hello().await;
        let accepted = client.call(2, "subscribe-events", first.clone()).await;
        assert!(accepted.get("result").is_some(), "{accepted}");
        assert_eq!(client.recv().await.unwrap()["params"]["snapshot"], true);
        let refused = client.call(3, "subscribe-events", second.clone()).await;
        assert!(
            refused.get("error").is_some(),
            "{first} then {second}: {refused}"
        );
        assert_eq!(refused.get("result"), None, "{refused}");
    }
}

/// EI6: an older client's snapshot-mode conflict keeps today's exact reply; only
/// a conflict involving `authority` gets the new wording.
#[tokio::test]
async fn a_legacy_snapshot_mode_conflict_keeps_its_reply() {
    let refusal = |id: u64, message: &str| {
        json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32602,
            "message": message,
            "data": {"code": "cerastream.params.invalid"}
        }})
    };
    for (first, second, message) in [
        (
            json!({"topics": ["status"], "snapshot": true}),
            json!({"topics": ["status"]}),
            "Changing status snapshot mode requires a new connection",
        ),
        (
            json!({"topics": ["status"], "snapshot": true}),
            json!({"topics": ["status"], "snapshot": true, "authority": true}),
            "Changing status snapshot or authority mode requires a new connection",
        ),
    ] {
        let (path, bus) = spawn_server();
        bus.initialize_lifecycle();
        let mut client = Client::connect(&path).await;
        client.hello().await;
        let accepted = client.call(2, "subscribe-events", first).await;
        assert!(accepted.get("result").is_some(), "{accepted}");
        assert_eq!(client.recv().await.unwrap()["params"]["snapshot"], true);
        let refused = client.call(3, "subscribe-events", second).await;
        assert_eq!(refused, refusal(3, message));
    }
}

fn status_event(streaming: bool) -> Event {
    let state = if streaming {
        StreamState::Streaming
    } else {
        StreamState::Idle
    };
    Event::status(state, streaming, None)
}

#[tokio::test]
async fn two_subscribers_receive_identical_event_sequences() {
    let (path, bus) = spawn_server();

    let mut a = Client::connect(&path).await;
    let mut b = Client::connect(&path).await;

    assert_eq!(a.hello().await["result"]["protocol"], "cerastream-ipc/1");
    assert_eq!(b.hello().await["result"]["protocol"], "cerastream-ipc/1");

    // Reading the subscribe response is the sync point: the server has already
    // registered the broadcast receiver by the time it replies.
    assert_eq!(
        a.subscribe().await["result"]["subscribed"]
            .as_array()
            .unwrap()
            .len(),
        EventTopic::ALL.len()
    );
    assert_eq!(
        b.subscribe().await["result"]["subscribed"]
            .as_array()
            .unwrap()
            .len(),
        EventTopic::ALL.len()
    );

    bus.publish(status_event(true));
    bus.publish(status_event(false));
    bus.publish(status_event(true));

    let mut a_seq = Vec::new();
    let mut b_seq = Vec::new();
    for _ in 0..3 {
        let ea = a.recv().await.unwrap();
        let eb = b.recv().await.unwrap();
        assert_eq!(ea["method"], "event");
        assert_eq!(eb["method"], "event");
        a_seq.push(ea["params"]["seq"].as_u64().unwrap());
        b_seq.push(eb["params"]["seq"].as_u64().unwrap());
    }
    assert_eq!(a_seq, vec![0, 1, 2]);
    assert_eq!(a_seq, b_seq, "both subscribers observe the same seq stream");
}

#[tokio::test]
async fn disconnecting_one_subscriber_does_not_stall_the_other() {
    let (path, bus) = spawn_server();

    let mut a = Client::connect(&path).await;
    let mut b = Client::connect(&path).await;
    a.hello().await;
    b.hello().await;
    a.subscribe().await;
    b.subscribe().await;

    bus.publish(status_event(true));
    assert_eq!(a.recv().await.unwrap()["params"]["seq"], 0);
    assert_eq!(b.recv().await.unwrap()["params"]["seq"], 0);

    // Client A vanishes mid-subscription.
    drop(a);

    // B must keep flowing — and promptly (the timeout in recv() is the stall guard).
    bus.publish(status_event(false));
    bus.publish(status_event(true));
    assert_eq!(b.recv().await.unwrap()["params"]["seq"], 1);
    assert_eq!(b.recv().await.unwrap()["params"]["seq"], 2);
}

#[tokio::test]
async fn malformed_line_yields_parse_error_and_connection_survives() {
    let (path, _bus) = spawn_server();
    let mut c = Client::connect(&path).await;
    c.hello().await;

    // A within-cap non-JSON line is recoverable.
    c.send_raw("this is not json").await;
    let err = c.recv().await.expect("parse error response");
    assert!(err["id"].is_null(), "parse error carries a null id");
    assert_eq!(err["error"]["code"], -32700);
    assert_eq!(
        err["error"]["data"]["code"],
        "cerastream.protocol.parse_error"
    );

    // The SAME connection still serves the next valid request.
    c.send(&json!({
        "jsonrpc": "2.0", "id": 9, "method": "set-bitrate", "params": { "max_bitrate": 6000 }
    }))
    .await;
    let ok = c.recv().await.unwrap();
    assert_eq!(ok["id"], 9);
    assert_eq!(ok["result"]["applied"]["max_bitrate"], 6000);
}

#[tokio::test]
async fn live_program_output_is_negotiated_in_capabilities_not_hello() {
    let (path, _bus) = spawn_server();
    let mut client = Client::connect(&path).await;
    let hello = client.hello().await;
    assert_eq!(hello["result"]["protocol"], "cerastream-ipc/1");
    assert!(hello["result"].get("features").is_none());

    let reply = client.call(2, "get-capabilities", json!({})).await;
    let features = reply["result"]["features"].as_array().unwrap();
    assert!(
        features.contains(&json!("live-program-output")),
        "{features:?}"
    );
}

#[tokio::test]
async fn pre_handshake_request_is_rejected_until_hello() {
    let (path, _bus) = spawn_server();
    let mut c = Client::connect(&path).await;

    c.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "stop" }))
        .await;
    let err = c.recv().await.unwrap();
    assert_eq!(err["error"]["code"], -32600);
    assert_eq!(
        err["error"]["data"]["code"],
        "cerastream.protocol.handshake_required"
    );

    // After hello, the same connection accepts commands.
    c.hello().await;
    c.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "stop" }))
        .await;
    assert_eq!(c.recv().await.unwrap()["result"]["state"], "idle");
}

#[tokio::test]
async fn oversized_line_closes_the_connection() {
    let (path, _bus) = spawn_server();
    let mut c = Client::connect(&path).await;
    c.hello().await;

    // One line larger than the 1 MiB cap with no newline → fatal framing error.
    let huge = "x".repeat(cerastream_ipc::constants::MAX_LINE_BYTES + 10);
    // The peer may close mid-write; tolerate a broken pipe.
    let _ = c.writer.write_all(huge.as_bytes()).await;
    let _ = c.writer.write_all(b"\n").await;
    let _ = c.writer.flush().await;

    // The server drops the connection: the read side reaches EOF.
    assert!(c.recv().await.is_none(), "connection should be closed");
}

/// An engine that hydrates a late `audio-level` subscriber with a canned snapshot,
/// delegating every other method to a [`NoopEngine`].
struct HydratingEngine {
    inner: NoopEngine,
}

#[async_trait]
impl EngineControl for HydratingEngine {
    async fn start(&self, p: StartParams) -> Result<StartResult, EngineError> {
        self.inner.start(p).await
    }
    async fn stop(&self, p: Option<StopParams>) -> Result<StopResult, EngineError> {
        self.inner.stop(p).await
    }
    async fn reload_config(
        &self,
        p: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        self.inner.reload_config(p).await
    }
    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        self.inner.set_bitrate(p).await
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        self.inner.switch_input(p).await
    }
    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        self.inner.switch_audio(p).await
    }
    async fn list_devices(
        &self,
        p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        self.inner.list_devices(p).await
    }
    async fn preview_session(
        &self,
        p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        self.inner.preview_session(p).await
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        self.inner.get_capabilities().await
    }
    async fn audio_meter_snapshot(&self) -> Option<Event> {
        Some(Event::audio_level(
            cerastream_ipc::MeterOwner::Sidecar,
            Some("usb:19f7:0003:SN-A".into()),
            &[-20.0],
            &[-14.0],
        ))
    }
}

#[tokio::test]
async fn late_audio_level_subscriber_is_hydrated_with_a_snapshot() {
    let path = unique_socket_path();
    let server = IpcServer::with_default_handshake(Arc::new(HydratingEngine { inner: NoopEngine }));
    let listener = bind_at(&path).expect("bind control socket");
    tokio::spawn(server.serve(listener));

    let mut c = Client::connect(&path).await;
    c.hello().await;
    // Subscribe including the audio-level topic: the subscribe reply comes first,
    // then a single hydration snapshot for this connection only.
    let reply = c.subscribe().await;
    assert_eq!(
        reply["result"]["subscribed"].as_array().unwrap().len(),
        EventTopic::ALL.len(),
        "subscribe-events defaults to every topic"
    );
    let hydration = c.recv().await.expect("hydration snapshot");
    assert_eq!(hydration["method"], "event");
    assert_eq!(hydration["params"]["type"], "audio-level");
    assert_eq!(hydration["params"]["source"]["owner"], "sidecar");
    assert_eq!(
        hydration["params"]["source"]["identity"],
        "usb:19f7:0003:SN-A"
    );
    assert_eq!(hydration["params"]["rms_db"][0], -20.0);
}

/// An engine whose meter published one level of the old target just before the new
/// targets applied: the reading is queued to every subscriber when the reply is made.
struct RebindingEngine {
    inner: NoopEngine,
    bus: std::sync::OnceLock<EventBus>,
}

fn level(db: f64) -> Event {
    Event::audio_level(cerastream_ipc::MeterOwner::Sidecar, None, &[db], &[db])
}

#[async_trait]
impl EngineControl for RebindingEngine {
    async fn start(&self, p: StartParams) -> Result<StartResult, EngineError> {
        self.inner.start(p).await
    }
    async fn stop(&self, p: Option<StopParams>) -> Result<StopResult, EngineError> {
        self.inner.stop(p).await
    }
    async fn reload_config(
        &self,
        p: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        self.inner.reload_config(p).await
    }
    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        self.inner.set_bitrate(p).await
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        self.inner.switch_input(p).await
    }
    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        self.inner.switch_audio(p).await
    }
    async fn list_devices(
        &self,
        p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        self.inner.list_devices(p).await
    }
    async fn preview_session(
        &self,
        p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        self.inner.preview_session(p).await
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        self.inner.get_capabilities().await
    }
    async fn set_meter_targets(
        &self,
        p: SetMeterTargetsParams,
    ) -> Result<SetMeterTargetsResult, EngineError> {
        let bus = self.bus.get().expect("the server's bus");
        bus.publish(status_event(true));
        bus.publish(level(-11.0));
        bus.fence(EventTopic::AudioLevel);
        Ok(SetMeterTargetsResult { targets: p.targets })
    }
}

/// The current-thread runtime makes the order exact: no connection task can run between
/// the old level's publication and the reply, so the level is queued on both.
#[tokio::test(flavor = "current_thread")]
async fn no_level_queued_before_a_rebind_follows_its_reply() {
    let path = unique_socket_path();
    let engine = Arc::new(RebindingEngine {
        inner: NoopEngine,
        bus: std::sync::OnceLock::new(),
    });
    let server = IpcServer::with_default_handshake(engine.clone());
    let bus = server.event_bus();
    engine.bus.set(bus.clone()).expect("set once");
    let listener = bind_at(&path).expect("bind control socket");
    tokio::spawn(server.serve(listener));
    let mut rebinding = Client::connect(&path).await;
    let mut watching = Client::connect(&path).await;
    for client in [&mut rebinding, &mut watching] {
        client.hello().await;
        client.subscribe().await;
    }

    rebinding
        .send(&json!({
            "jsonrpc": "2.0", "id": 7, "method": "set-meter-targets",
            "params": { "targets": [{ "input_id": "x", "device": "hw:CARD=B" }] }
        }))
        .await;
    let reply = rebinding.recv().await.expect("reply");
    assert_eq!(reply["id"], 7, "{reply}");
    assert_eq!(reply["result"]["targets"][0]["device"], "hw:CARD=B");
    bus.publish(level(-22.0));

    for (who, client) in [("rebinding", &mut rebinding), ("watching", &mut watching)] {
        let status = client.recv().await.expect("the queued status");
        assert_eq!(
            status["params"]["type"], "status",
            "{who}: other topics stay"
        );
        let next = client.recv().await.expect("a level");
        assert_eq!(
            next["params"]["rms_db"][0], -22.0,
            "{who}: the old target's queued level must not follow the reply: {next}"
        );
    }
}

/// A minimal valid `start` payload (the dispatch guard rejects a zero port or an
/// inverted bitrate pair before the engine is reached).
fn start_params() -> Value {
    json!({
        "pipeline": "h264_camlink_1080p",
        "srt": { "host": "relay", "port": 8890, "latency_ms": 2000 },
        "bitrate": { "min_bitrate": 500, "max_bitrate": 6000 }
    })
}

/// An engine whose `start` parks until the test releases it, so a long RPC can be
/// held open deterministically — no sleeps, no timing assumptions.
struct BlockingEngine {
    inner: NoopEngine,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl EngineControl for BlockingEngine {
    async fn start(&self, p: StartParams) -> Result<StartResult, EngineError> {
        self.entered.notify_one();
        self.release.notified().await;
        self.inner.start(p).await
    }
    async fn stop(&self, p: Option<StopParams>) -> Result<StopResult, EngineError> {
        self.inner.stop(p).await
    }
    async fn reload_config(
        &self,
        p: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        self.inner.reload_config(p).await
    }
    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        self.inner.set_bitrate(p).await
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        self.inner.switch_input(p).await
    }
    async fn switch_audio(&self, p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        self.inner.switch_audio(p).await
    }
    async fn list_devices(
        &self,
        p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        self.inner.list_devices(p).await
    }
    async fn preview_session(
        &self,
        p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        self.inner.preview_session(p).await
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        self.inner.get_capabilities().await
    }
}

/// A connection used to await one `start` inline in its inbound arm, so for the
/// whole call it forwarded no status, config-phase, audio-level or error event —
/// defeating the advertised request/event multiplexing during precisely the
/// longest and most operationally important RPCs (`change-config` declares a
/// 65 s worst case) and eventually lagging the subscriber.
#[tokio::test]
async fn a_blocked_rpc_does_not_stop_events_reaching_that_same_connection() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let path = unique_socket_path();
    let server = IpcServer::with_default_handshake(Arc::new(BlockingEngine {
        inner: NoopEngine,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }));
    let bus = server.event_bus();
    let listener = bind_at(&path).expect("bind control socket");
    tokio::spawn(server.serve(listener));

    let mut c = Client::connect(&path).await;
    c.hello().await;
    c.subscribe().await;

    c.send(&json!({
        "jsonrpc": "2.0", "id": 7, "method": "start",
        "params": start_params()
    }))
    .await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the engine call is in flight");

    bus.publish(status_event(true));
    let event = c
        .recv()
        .await
        .expect("an event published during a blocked RPC must still be forwarded");
    assert_eq!(
        event["method"], "event",
        "the event must arrive BEFORE the RPC reply, got {event}"
    );
    assert_eq!(event["params"]["type"], "status");

    release.notify_one();
    let reply = c.recv().await.expect("the RPC still answers");
    assert_eq!(reply["id"], 7, "and the reply is the one that was blocked");
    assert_eq!(reply["result"]["session_id"], "sess-1");
}

/// The ordering half of the same change: only ONE dispatch may be in flight per
/// connection, so a client that pipelines two requests still gets its replies in
/// request order from the single writer.
#[tokio::test]
async fn pipelined_requests_are_answered_one_at_a_time_in_order() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let path = unique_socket_path();
    let server = IpcServer::with_default_handshake(Arc::new(BlockingEngine {
        inner: NoopEngine,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }));
    let listener = bind_at(&path).expect("bind control socket");
    tokio::spawn(server.serve(listener));

    let mut c = Client::connect(&path).await;
    c.hello().await;

    c.send(&json!({
        "jsonrpc": "2.0", "id": 10, "method": "start", "params": start_params()
    }))
    .await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the first call is in flight");
    c.send(&json!({
        "jsonrpc": "2.0", "id": 11, "method": "stop", "params": {}
    }))
    .await;

    release.notify_one();
    assert_eq!(c.recv().await.expect("first reply")["id"], 10);
    assert_eq!(c.recv().await.expect("second reply")["id"], 11);
}
