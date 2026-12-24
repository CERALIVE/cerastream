//! A connection's reader, dispatch and single writer, over a real Unix socket.
//!
//! The server runs on a runtime of its own thread. By default that is one
//! current-thread worker with a paused clock, so one worker drives every
//! connection task and only the server's own timers move its time.
//! `one_real_worker` runs the tests whose closing connection drains while the
//! client reads, which a paused clock would cut short at the close deadline. The
//! clients run on the test's runtime. Order comes only from barriers: the first
//! bytes of a line the client has received while the rest cannot fit the socket
//! (the partial-line acknowledgement), and engine seams parked on oneshots. The
//! only sleep is the probe's `list-devices` seam, which moves the server's paused
//! clock past the stall limit; `WAIT` only bounds failures.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::time::timeout;

use cerastream_ipc::bus::{EventBus, DEFAULT_BUS_CAPACITY};
use cerastream_ipc::constants::MAX_LINE_BYTES;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::EventTopic;
use cerastream_ipc::messages::{
    AppliedBitrate, GetCapabilitiesResult, ListDevicesParams, ListDevicesResult,
    PreviewSessionParams, PreviewSessionResult, ReloadConfigParams, ReloadConfigResult,
    SetBitrateParams, SetBitrateResult, SetMeterTargetsParams, SetMeterTargetsResult, StartParams,
    StartResult, StopParams, StopResult, StreamState, SwitchAudioParams, SwitchAudioResult,
    SwitchInputParams, SwitchInputResult,
};
use cerastream_ipc::server::{bind_at, IpcServer};
use cerastream_ipc::MeterOwner;

mod stop_delivery_trace;

const WAIT: Duration = Duration::from_secs(5);
/// Far larger than the host's default AF_UNIX send buffer (212992 bytes), so the
/// server's writer stays inside such a line until the client reads on.
const BIG: usize = 2 * 1024 * 1024;
const STALL: Duration = Duration::from_millis(100);

type Hook<T> = Mutex<Option<T>>;

fn hook<T>(value: T) -> Hook<T> {
    Mutex::new(Some(value))
}

fn fire(hook: &Hook<oneshot::Sender<()>>) {
    let signal = hook.lock().unwrap().take();
    if let Some(signal) = signal {
        let _ = signal.send(());
    }
}

fn unused<T>() -> Result<T, EngineError> {
    Err(EngineError::Internal("not used by these tests".into()))
}

/// One `set-meter-targets` call's seams: the level (RMS dBFS) it publishes after
/// its fence, the signal it fires then, and the release it waits on.
struct Retarget {
    rms: f64,
    published: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// A call's seams, with the receiver its publication fires and its release.
fn retarget(rms: f64) -> (Retarget, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (published, publication) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let call = Retarget {
        rms,
        published,
        release: released,
    };
    (call, publication, release)
}

/// An engine whose calls signal through, or park on, the seams a test arms.
#[derive(Default)]
struct Probe {
    /// Admit graph-changing calls into their own task, as the engine does.
    permits: bool,
    /// How many Stops return at once before the Stop seams below are used.
    stops_before_seams: usize,
    stops_seen: AtomicUsize,
    stop_entered: Hook<oneshot::Sender<()>>,
    stop_release: Hook<oneshot::Receiver<()>>,
    stop_returned: Hook<oneshot::Sender<()>>,
    /// Whether this connection's close had already been reported when a Stop entered.
    stop_saw_closed: Mutex<Option<bool>>,
    bitrate_entered: Hook<oneshot::Sender<()>>,
    bitrate_release: Hook<oneshot::Receiver<()>>,
    bitrate_calls: AtomicUsize,
    /// Carried in every `set-bitrate` reply, to make replies a known size.
    reply_padding: Option<String>,
    /// Whether `audio_meter_snapshot` has a reading; the seams below shape it.
    hydrates: bool,
    hydration_entered: Hook<oneshot::Sender<()>>,
    hydration_release: Hook<oneshot::Receiver<()>>,
    /// Fired once `list-devices` has waited twice the stall limit on the server's clock.
    past_stall_limit: Hook<oneshot::Sender<()>>,
    closed: Hook<oneshot::Sender<()>>,
    /// Fired when the server next asks for an authority snapshot.
    authority_asked: Hook<oneshot::Sender<()>>,
    /// Where `set-meter-targets` fences `audio-level` and publishes a level of the
    /// new targets before it returns, as the engine's meter does under its lock.
    meter_bus: Mutex<Option<EventBus>>,
    /// Each `set-meter-targets` call's seams, in call order.
    retargets: Mutex<VecDeque<Retarget>>,
    /// The input whose `switch-input` calls wait for their picture to start.
    switch_waits: Option<&'static str>,
    switch_entered: Hook<oneshot::Sender<()>>,
    /// Holds the first `switch-input`; the ones after it return at once.
    switch_release: Hook<oneshot::Receiver<()>>,
    /// A level the meter publishes on `meter_bus` while it refuses a hydration,
    /// as E3's owed-snapshot repayment does.
    repayment: Mutex<Option<Event>>,
}

#[async_trait]
impl EngineControl for Probe {
    fn lifecycle_permit(&self) -> Result<Option<Box<dyn Send>>, EngineError> {
        Ok(self.permits.then(|| Box::new(()) as Box<dyn Send>))
    }

    fn connection_closed(&self) {
        fire(&self.closed);
    }

    fn authority_snapshot(&self, bus: &EventBus) -> Option<EventEnvelope> {
        fire(&self.authority_asked);
        bus.cached_snapshot()
    }

    async fn set_meter_targets(
        &self,
        params: SetMeterTargetsParams,
    ) -> Result<SetMeterTargetsResult, EngineError> {
        let call = self.retargets.lock().unwrap().pop_front();
        if let Some(call) = call {
            let bus = self.meter_bus.lock().unwrap().clone();
            let bus = bus.expect("a retarget test sets the meter's bus");
            bus.fence(EventTopic::AudioLevel);
            bus.publish(Event::audio_level(
                MeterOwner::Sidecar,
                None,
                &[call.rms],
                &[call.rms + 6.0],
            ));
            let _ = call.published.send(());
            let _ = call.release.await;
        }
        Ok(SetMeterTargetsResult {
            targets: params.targets,
        })
    }

    async fn stop(&self, _params: Option<StopParams>) -> Result<StopResult, EngineError> {
        if self.stops_seen.fetch_add(1, Ordering::SeqCst) >= self.stops_before_seams {
            let closed = self.closed.lock().unwrap().is_none();
            *self.stop_saw_closed.lock().unwrap() = Some(closed);
            fire(&self.stop_entered);
            let release = self.stop_release.lock().unwrap().take();
            if let Some(release) = release {
                let _ = release.await;
            }
            fire(&self.stop_returned);
        }
        Ok(StopResult {
            attempt_id: None,
            outcome: None,
            state: StreamState::Idle,
        })
    }

    async fn set_bitrate(&self, p: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
        self.bitrate_calls.fetch_add(1, Ordering::SeqCst);
        fire(&self.bitrate_entered);
        let release = self.bitrate_release.lock().unwrap().take();
        if let Some(release) = release {
            let _ = release.await;
        }
        Ok(SetBitrateResult {
            applied: AppliedBitrate {
                max_bitrate: p.max_bitrate,
            },
            bitrate_control: None,
            reason: self.reply_padding.clone(),
        })
    }

    async fn audio_meter_snapshot(&self) -> Option<Event> {
        if !self.hydrates {
            let repayment = self.repayment.lock().unwrap().take();
            if let Some(repayment) = repayment {
                let bus = self.meter_bus.lock().unwrap().clone();
                bus.expect("a repayment test sets the meter's bus")
                    .publish(repayment);
            }
            return None;
        }
        fire(&self.hydration_entered);
        let release = self.hydration_release.lock().unwrap().take();
        if let Some(release) = release {
            let _ = release.await;
        }
        Some(Event::audio_level(
            MeterOwner::Sidecar,
            None,
            &[HYDRATION_RMS],
            &[HYDRATION_RMS + 6.0],
        ))
    }

    async fn list_devices(
        &self,
        _p: Option<ListDevicesParams>,
    ) -> Result<ListDevicesResult, EngineError> {
        tokio::time::sleep(STALL * 2).await;
        fire(&self.past_stall_limit);
        unused()
    }

    async fn start(&self, _p: StartParams) -> Result<StartResult, EngineError> {
        unused()
    }
    async fn reload_config(
        &self,
        _p: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        unused()
    }
    async fn switch_input(&self, p: SwitchInputParams) -> Result<SwitchInputResult, EngineError> {
        fire(&self.switch_entered);
        let release = self.switch_release.lock().unwrap().take();
        if let Some(release) = release {
            let _ = release.await;
        }
        Ok(SwitchInputResult {
            active_input: p.input_id,
            mode: p.mode,
        })
    }
    fn switch_waiting(&self, input_id: &str) -> bool {
        self.switch_waits == Some(input_id)
    }
    async fn switch_audio(&self, _p: SwitchAudioParams) -> Result<SwitchAudioResult, EngineError> {
        unused()
    }
    async fn preview_session(
        &self,
        _p: PreviewSessionParams,
    ) -> Result<PreviewSessionResult, EngineError> {
        unused()
    }
    async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
        unused()
    }
}

fn unique_socket_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("cs-stop-{}-{n}.sock", std::process::id()))
}

fn one_paused_worker() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("one-worker runtime")
}

/// Real time on one worker: for tests whose closing connection drains while the
/// client reads, which a paused clock would cut short at the close deadline.
fn one_real_worker() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("one-worker runtime")
}

/// A server on a runtime of its own thread.
struct TestServer {
    path: PathBuf,
    bus: EventBus,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    /// One current-thread worker with a paused clock: the server's time moves only
    /// to its own next timer, once idle.
    async fn spawn(server: IpcServer) -> Self {
        Self::spawn_with(server, one_paused_worker).await
    }

    async fn spawn_with(server: IpcServer, runtime: fn() -> tokio::runtime::Runtime) -> Self {
        Self::spawn_traced(server, runtime, None).await
    }

    async fn spawn_traced(
        server: IpcServer,
        runtime: fn() -> tokio::runtime::Runtime,
        receipt: Option<stop_delivery_trace::Receipt>,
    ) -> Self {
        stop_delivery_trace::install();
        let path = unique_socket_path();
        let bus = server.event_bus();
        let (bound, ready) = oneshot::channel();
        let (stop, stopped) = oneshot::channel::<()>();
        let at = path.clone();
        let thread = std::thread::spawn(move || {
            stop_delivery_trace::arm(receipt);
            runtime().block_on(async move {
                let listener = bind_at(&at).expect("bind control socket");
                let _ = bound.send(());
                tokio::select! {
                    _ = server.serve(listener) => {}
                    _ = stopped => {}
                }
            });
        });
        timeout(WAIT, ready)
            .await
            .expect("the server bound its socket")
            .expect("the server thread is alive");
        Self {
            path,
            bus,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Move the server's clock past twice the stall limit from another connection,
    /// returned so that its close does not count as the one under test.
    async fn pass_twice_the_stall_limit(&self, past: oneshot::Receiver<()>) -> Client {
        let mut other = Client::connect(&self.path).await;
        other.hello().await;
        other.send(request(7, "list-devices", json!({}))).await;
        timeout(WAIT, past)
            .await
            .expect("the server's clock passed twice the stall limit")
            .unwrap();
        other
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Client {
    async fn connect(path: &Path) -> Self {
        let (reader, writer) = UnixStream::connect(path)
            .await
            .expect("connect")
            .into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    async fn send(&mut self, value: Value) {
        let mut line = serde_json::to_string(&value).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let read = timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .expect("read timed out")
            .expect("read");
        (read > 0).then_some(line)
    }

    /// The next line as JSON; `what` names the expectation if none arrives, by EOF
    /// or within `WAIT`.
    async fn expect(&mut self, what: &str) -> Value {
        let mut line = String::new();
        let read = timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("{what}: read timed out"))
            .expect("read");
        assert!(read > 0, "{what}");
        serde_json::from_str(line.trim_end()).expect("one JSON value per line")
    }

    async fn recv(&mut self) -> Value {
        self.expect("a line, not EOF").await
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(request(id, method, params)).await;
        self.recv().await
    }

    async fn hello(&mut self) {
        let params = json!({ "protocol": "cerastream-ipc/1", "client": "itest/1" });
        let reply = self.call(1, "hello", params).await;
        assert!(reply.get("result").is_some(), "{reply}");
    }

    async fn subscribe(&mut self, params: Value) {
        let reply = self.call(2, "subscribe-events", params).await;
        assert!(reply.get("result").is_some(), "{reply}");
    }

    async fn subscribe_authority(&mut self, topics: Value) {
        self.subscribe(json!({"topics": topics, "snapshot": true, "authority": true}))
            .await;
        assert_eq!(self.recv().await["params"]["snapshot"], true);
    }

    /// The acknowledgement seam: the first bytes of a line the server has started
    /// on this socket and cannot finish until this client reads on.
    async fn partial_line(&mut self) {
        let buffered = timeout(WAIT, self.reader.fill_buf())
            .await
            .expect("the server started the line")
            .expect("read");
        assert!(!buffered.is_empty(), "EOF instead of a line");
        assert!(
            !buffered.contains(&b'\n'),
            "the line must still be in progress"
        );
    }

    async fn mid_line(&mut self, bus: &EventBus) {
        self.subscribe(json!({"topics": ["status", "error"]})).await;
        self.big_error_line(bus).await;
    }

    async fn big_error_line(&mut self, bus: &EventBus) {
        bus.publish(error_event("x".repeat(BIG)));
        self.partial_line().await;
    }

    /// Nothing the server sent is waiting, neither buffered here nor in the socket.
    fn nothing_sent(&mut self) -> bool {
        let mut byte = [0_u8; 1];
        self.reader.buffer().is_empty()
            && matches!(
                self.reader.get_ref().try_read(&mut byte),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            )
    }

    async fn finish_line(&mut self, what: &str) {
        let mut rest = String::new();
        let read = timeout(WAIT, self.reader.read_line(&mut rest))
            .await
            .unwrap_or_else(|_| panic!("{what}: read timed out"));
        assert!(
            read.is_ok() && rest.len() > BIG && rest.ends_with('\n'),
            "{what}: {read:?}"
        );
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn stop(id: u64) -> Value {
    request(id, "stop", json!({}))
}

fn set_bitrate(id: u64) -> Value {
    request(id, "set-bitrate", json!({"max_bitrate": 6000}))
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

fn status(state: StreamState) -> Event {
    Event::status(state, state == StreamState::Streaming, None)
}

async fn plain_server() -> TestServer {
    let server = TestServer::spawn_with(
        IpcServer::with_default_handshake(Arc::new(Probe::default())),
        one_real_worker,
    )
    .await;
    server.bus.initialize_lifecycle();
    server
}

/// Proof 4c: a Stop arriving while its own socket is mid-line is read and
/// dispatched at once, and its reply is the next line after that one, ahead of
/// events already queued behind it.
#[tokio::test]
async fn a_stop_sent_while_its_socket_is_mid_line_is_read_at_once_and_answered_next() {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let probe = Arc::new(Probe {
        stop_entered: hook(entered_tx),
        stop_release: hook(release_rx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    server.bus.publish(status(StreamState::Streaming));
    server.bus.publish(error_event("queued".into()));
    client.send(stop(9)).await;

    timeout(WAIT, entered)
        .await
        .expect("the Stop was not read while a line was in progress on its socket")
        .unwrap();
    // Finish the line while the Stop is still deciding: the writer goes idle with
    // queued events available and the Stop's reply not yet made.
    client.finish_line("a whole line").await;
    release.send(()).unwrap();

    let next = client.recv().await;
    assert_eq!(
        next["id"], 9,
        "the Stop's reply must be the next line after the one in progress: {next}"
    );
    assert_eq!(client.recv().await["params"]["type"], "status");
    assert_eq!(client.recv().await["params"]["reason"], "queued");
}

/// A reply that becomes ready while a line is going out waits for that line: no
/// NDJSON line is ever cut short by another.
#[tokio::test]
async fn a_reply_ready_while_a_line_is_in_progress_waits_for_that_line() {
    let (entered_tx, entered) = oneshot::channel();
    let probe = Arc::new(Probe {
        bitrate_entered: hook(entered_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    client.send(set_bitrate(5)).await;
    // The call returns in the poll that fired this, so its reply is queued before
    // the writer can make any further progress.
    timeout(WAIT, entered)
        .await
        .expect("the request was read while a line was in progress")
        .unwrap();

    client
        .finish_line("a reply that became ready mid-line must not cut that line short")
        .await;
    assert_eq!(client.recv().await["id"], 5);
}

/// Each parsed Stop holds event lines until its own reply starts: the reply to an
/// earlier Stop does not release the hold a later Stop placed.
#[tokio::test]
async fn every_parsed_stop_holds_event_lines_until_its_own_reply_starts() {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let probe = Arc::new(Probe {
        stops_before_seams: 1,
        stop_entered: hook(entered_tx),
        stop_release: hook(release_rx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    server.bus.publish(status(StreamState::Streaming));
    client.send(stop(9)).await;
    client.send(stop(10)).await;

    timeout(WAIT, entered)
        .await
        .expect("the second Stop was read once the first was answered")
        .unwrap();
    client.finish_line("a whole line").await;
    assert_eq!(client.recv().await["id"], 9);
    release.send(()).unwrap();

    let next = client.recv().await;
    assert_eq!(
        next["id"], 10,
        "a Stop parsed behind another keeps event lines held until its own reply: {next}"
    );
    assert_eq!(client.recv().await["params"]["type"], "status");
}

/// A peer owed a Stop reply that reads nothing for the stall limit is
/// disconnected: a failure of that connection only, while the Stop runs to its
/// own outcome.
#[tokio::test]
async fn a_peer_that_reads_nothing_while_owed_a_stop_reply_is_disconnected_and_the_stop_completes()
{
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let (returned_tx, returned) = oneshot::channel();
    let (closed_tx, closed) = oneshot::channel();
    let probe = Arc::new(Probe {
        permits: true,
        stop_entered: hook(entered_tx),
        stop_release: hook(release_rx),
        stop_returned: hook(returned_tx),
        closed: hook(closed_tx),
        ..Probe::default()
    });
    let server =
        TestServer::spawn(IpcServer::with_default_handshake(probe).with_output_stall_limit(STALL))
            .await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    client.send(stop(9)).await;
    timeout(WAIT, entered)
        .await
        .expect("the Stop reached the engine")
        .unwrap();

    timeout(WAIT, closed)
        .await
        .expect("a peer that reads nothing while owed a Stop reply must be disconnected")
        .unwrap();
    release
        .send(())
        .expect("the Stop's dispatch outlives its connection");
    timeout(WAIT, returned)
        .await
        .expect("the Stop runs to its own outcome after its connection closed")
        .unwrap();
    let mut rest = Vec::new();
    timeout(WAIT, client.reader.read_to_end(&mut rest))
        .await
        .expect("EOF")
        .expect("read");
    assert!(
        !rest.contains(&b'\n'),
        "the stalled line ends cut at EOF and no reply follows it"
    );
    Client::connect(&server.path).await.hello().await;
}

/// The stall limit counts from the Stop's parse: a peer that had already read
/// nothing for longer than the limit is not closed the moment its Stop is parsed.
#[tokio::test]
async fn a_stall_that_began_before_the_stop_is_not_held_against_it() {
    let (entered_tx, entered) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let (closed_tx, _closed) = oneshot::channel();
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        permits: true,
        stop_entered: hook(entered_tx),
        stop_release: hook(release_rx),
        closed: hook(closed_tx),
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(
        IpcServer::with_default_handshake(probe.clone()).with_output_stall_limit(STALL),
    )
    .await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    let _other = server.pass_twice_the_stall_limit(past).await;

    client.send(stop(9)).await;
    timeout(WAIT, entered)
        .await
        .expect("the Stop reached the engine")
        .unwrap();
    assert_eq!(
        *probe.stop_saw_closed.lock().unwrap(),
        Some(false),
        "a peer idle past the limit before its Stop must not be closed when the Stop is parsed"
    );
}

/// The stall limit is armed only while a Stop's reply is owed: a peer that reads
/// slowly while owed any other reply keeps its connection past the limit.
#[tokio::test]
async fn a_peer_slow_to_read_while_owed_no_stop_reply_stays_connected() {
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server =
        TestServer::spawn(IpcServer::with_default_handshake(probe).with_output_stall_limit(STALL))
            .await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    // Its bytes are in the socket before the timer below exists, and a paused
    // clock polls I/O before it advances: the reply is queued behind the line first.
    client.send(set_bitrate(5)).await;
    let _other = server.pass_twice_the_stall_limit(past).await;

    client
        .finish_line("a peer owed no Stop reply must not be disconnected for reading slowly")
        .await;
    assert_eq!(client.recv().await["id"], 5);
}

/// A ready write always wins over an expired stall deadline, even with a zero
/// limit: every Stop reply a reading peer is owed reaches it.
#[tokio::test]
async fn a_ready_write_always_beats_an_expired_stall_deadline() {
    let server = TestServer::spawn(
        IpcServer::with_default_handshake(Arc::new(Probe::default()))
            .with_output_stall_limit(Duration::ZERO),
    )
    .await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    for id in 10..74 {
        client.send(stop(id)).await;
        let reply = client
            .expect("a ready write must never lose to an expired stall deadline")
            .await;
        assert_eq!(reply["id"], id, "{reply}");
    }
}

/// A Stop runs in its own task even when the engine grants it no permit, so it
/// reaches its outcome after its connection fails mid-line.
#[tokio::test]
async fn a_stop_the_engine_grants_no_permit_still_completes_after_its_connection_fails() {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let (returned_tx, returned) = oneshot::channel();
    let (closed_tx, closed) = oneshot::channel();
    let probe = Arc::new(Probe {
        stop_entered: hook(entered_tx),
        stop_release: hook(release_rx),
        stop_returned: hook(returned_tx),
        closed: hook(closed_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    client.send(stop(9)).await;
    timeout(WAIT, entered)
        .await
        .expect("the Stop reached the engine")
        .unwrap();

    drop(client);
    timeout(WAIT, closed)
        .await
        .expect("fixture: the connection failed writing to a vanished peer")
        .unwrap();
    release
        .send(())
        .expect("a Stop the engine grants no permit outlives its failed connection");
    timeout(WAIT, returned)
        .await
        .expect("the Stop runs to its own outcome after its connection failed")
        .unwrap();
}

/// A peer that half-closes after a request still gets the line in progress and
/// that request's reply before the server closes the connection.
#[tokio::test]
async fn a_peer_that_half_closes_after_a_request_still_gets_its_line_and_reply() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    client.send(set_bitrate(5)).await;
    client.writer.shutdown().await.unwrap();

    client
        .finish_line("a half-closed peer still gets the line in progress")
        .await;
    let reply = client
        .expect("a half-closed peer still gets the reply to its last request")
        .await;
    assert_eq!(reply["id"], 5, "{reply}");
    assert_eq!(client.line().await, None, "then the connection closes");
}

/// A peer that sends requests but reads nothing stops being read once its queued
/// replies reach the bound, instead of growing them without limit; every reply
/// still arrives once it reads.
#[tokio::test]
async fn a_peer_that_reads_nothing_cannot_grow_its_reply_backlog_past_the_bound() {
    const PAD: usize = 64 * 1024;
    const REQUESTS: u64 = 40;
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        reply_padding: Some("x".repeat(PAD)),
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    for id in 0..REQUESTS {
        client.send(set_bitrate(100 + id)).await;
    }
    let _other = server.pass_twice_the_stall_limit(past).await;

    let served = probe.bitrate_calls.load(Ordering::SeqCst);
    assert!(
        served * PAD <= MAX_LINE_BYTES + PAD,
        "a peer that reads nothing must not grow its queued replies past the bound: \
         {served} replies of {PAD} bytes were queued"
    );
    client.finish_line("the line in progress").await;
    for id in 0..REQUESTS {
        assert_eq!(
            client.recv().await["id"],
            100 + id,
            "every reply arrives in order"
        );
    }
}

/// A pending audio-level hydration keeps base order: the line in progress drains
/// and the subscribe reply and its snapshot go out before the engine is asked, but
/// a Stop sent meanwhile is read only once the hydration returns, and no event line
/// starts before it. Then the hydration, the Stop's reply, and the event.
#[tokio::test]
async fn a_pending_hydration_lets_the_line_drain_and_holds_later_requests_and_events() {
    let (hydrating_tx, hydrating) = oneshot::channel();
    let (hydrate, hydrate_rx) = oneshot::channel();
    let (entered_tx, mut entered) = oneshot::channel();
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        hydrates: true,
        hydration_entered: hook(hydrating_tx),
        hydration_release: hook(hydrate_rx),
        stop_entered: hook(entered_tx),
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe(json!({"topics": ["status", "error"], "snapshot": true}))
        .await;
    assert_eq!(client.recv().await["params"]["snapshot"], true);
    client.big_error_line(&server.bus).await;
    let topics = json!({"topics": ["status", "error", "audio-level"], "snapshot": true});
    client.send(request(3, "subscribe-events", topics)).await;
    client.send(stop(9)).await;

    client
        .finish_line("the line in progress drains while a hydration is pending")
        .await;
    assert_eq!(client.recv().await["id"], 3, "the subscribe reply");
    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "its snapshot"
    );
    timeout(WAIT, hydrating)
        .await
        .expect("fixture: the hydration is parked")
        .unwrap();
    server.bus.publish(error_event("during".into()));
    // Once the server is idle, it has read and started all it may.
    let _other = server.pass_twice_the_stall_limit(past).await;
    assert!(
        entered.try_recv().is_err(),
        "a Stop sent while a hydration is pending is read once it returns, as in base"
    );

    hydrate.send(()).unwrap();
    assert_eq!(
        client.expect("the hydration follows its snapshot").await["params"]["type"],
        "audio-level",
        "the hydration comes before every later line"
    );
    assert_eq!(client.recv().await["id"], 9, "then the Stop's reply");
    assert_eq!(
        client.recv().await["params"]["reason"],
        "during",
        "then the event"
    );
}

/// The engine is asked for an audio-level hydration only once every line before it
/// is written, as in base: while an older line is still blocked on the socket, the
/// subscribe is read and answered but the meter call does not start, so a meter
/// read that blocks its worker (the engine's exposure, removed by E3) cannot start
/// earlier than in base. Then base order: the older line, the subscribe reply, its
/// snapshot, the hydration.
#[tokio::test]
async fn the_engine_is_asked_for_a_hydration_only_once_the_lines_before_it_are_written() {
    let (hydrating_tx, mut hydrating) = oneshot::channel();
    let (hydrate, hydrate_rx) = oneshot::channel();
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        hydrates: true,
        hydration_entered: hook(hydrating_tx),
        hydration_release: hook(hydrate_rx),
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe(json!({"topics": ["status", "error"], "snapshot": true}))
        .await;
    assert_eq!(client.recv().await["params"]["snapshot"], true);
    client.big_error_line(&server.bus).await;
    let topics = json!({"topics": ["status", "error", "audio-level"], "snapshot": true});
    client.send(request(3, "subscribe-events", topics)).await;
    // Once the server is idle, it has read the subscribe and queued its replies.
    let _other = server.pass_twice_the_stall_limit(past).await;
    assert!(
        hydrating.try_recv().is_err(),
        "the engine is not asked for the hydration while an older line is still blocked"
    );

    client.finish_line("the older line").await;
    assert_eq!(client.recv().await["id"], 3, "the subscribe reply");
    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "its snapshot"
    );
    timeout(WAIT, &mut hydrating)
        .await
        .expect("the engine is asked once the lines before it are written")
        .unwrap();
    hydrate.send(()).unwrap();
    assert_eq!(
        client.recv().await["params"]["type"],
        "audio-level",
        "then the hydration"
    );
}

/// W3's timing pin (a): an authority resubscribe read behind a blocked line asks
/// the engine for its snapshot at once, while that line is still blocked, which
/// base never did (it was still inside `write_all`). So the engine's reader must
/// never wait for a lock the worker could block on; the real engine's reader is
/// proven in the engine crate (W3 b). Then base order: the line, the reply, the
/// snapshot.
#[tokio::test]
async fn an_authority_resubscribe_behind_a_blocked_line_asks_for_its_snapshot_before_the_line_drains(
) {
    let probe = Arc::new(Probe::default());
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe_authority(json!(["status", "error"])).await;
    let (asked_tx, asked) = oneshot::channel();
    *probe.authority_asked.lock().unwrap() = Some(asked_tx);
    client.big_error_line(&server.bus).await;
    let again = json!({"topics": ["status", "error"], "snapshot": true, "authority": true});
    client.send(request(3, "subscribe-events", again)).await;
    timeout(WAIT, asked)
        .await
        .expect("the engine is asked for the resubscribe's snapshot while an older line is still blocked")
        .unwrap();

    client.finish_line("the older line").await;
    assert_eq!(client.recv().await["id"], 3, "the resubscribe reply");
    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "its snapshot"
    );
}

/// ADR-0007's retarget cut, on the connection that sent the change: a level the
/// meter publishes after the fence while the call still runs is held, never
/// dropped, until that call's reply is queued, so every level before the reply was
/// published before the change. The server is idle with that level in the ring
/// and the reply withheld, so its writer had every chance to start the level.
#[tokio::test]
async fn a_level_published_after_a_retarget_fence_waits_for_that_calls_reply() {
    let (past_tx, past) = oneshot::channel();
    let (call, published, release) = retarget(B_RMS);
    let probe = Arc::new(Probe {
        past_stall_limit: hook(past_tx),
        retargets: Mutex::new(VecDeque::from([call])),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    *probe.meter_bus.lock().unwrap() = Some(server.bus.clone());
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe(json!({"topics": ["audio-level"]})).await;
    let targets = json!({"targets": [{"input_id": "x", "device": "hw:CARD=B"}]});
    client.send(request(3, "set-meter-targets", targets)).await;
    timeout(WAIT, published)
        .await
        .expect("the engine fenced and published a level of the new targets")
        .unwrap();
    // Once the server is idle, its writer has had the level and no reply to send.
    let _other = server.pass_twice_the_stall_limit(past).await;
    assert!(
        client.nothing_sent(),
        "a level published after the retarget's fence waits for that call's reply"
    );

    release.send(()).unwrap();
    assert_eq!(
        client.recv().await["id"],
        3,
        "the retarget's reply comes first"
    );
    let level = client.expect("the held level follows the reply").await;
    assert_eq!(level["params"]["type"], "audio-level", "{level}");
}

/// Card B's and card C's readings, the probe's hydration, and a later level,
/// told apart on the wire.
const B_RMS: f64 = -12.0;
const C_RMS: f64 = -30.0;
const HYDRATION_RMS: f64 = -20.0;
const NEXT_RMS: f64 = -40.0;
const REPAID_RMS: f64 = -25.0;
/// Echoed in its reply, a target this long makes a reply far larger than the
/// socket buffer, while the request stays within the 1 MiB line cap.
const REPLY_PADDING: usize = 768 * 1024;

/// Input `x` on `device`, in a list whose reply stays the line in progress.
fn big_targets(device: &str) -> Value {
    let device = format!("{device},{}", "x".repeat(REPLY_PADDING));
    json!({"targets": [{"input_id": "x", "device": device}]})
}

/// C1, two pipelined retargets on one connection: input `x` names card B, then
/// card C. Retarget 1's level (B) is held behind its reply. That reply is too
/// large for the socket, so while it is still being written the connection reads
/// and dispatches retarget 2, which fences B and publishes C. A held level is
/// checked again when it would start: B, fenced, never follows reply 2 under C's
/// acknowledged mapping; C does.
#[tokio::test]
async fn a_held_level_a_later_retarget_fenced_never_follows_that_retargets_reply() {
    let (past_tx, past) = oneshot::channel();
    let (to_b, b_published, b_release) = retarget(B_RMS);
    let (to_c, c_published, c_release) = retarget(C_RMS);
    let probe = Arc::new(Probe {
        past_stall_limit: hook(past_tx),
        retargets: Mutex::new(VecDeque::from([to_b, to_c])),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    *probe.meter_bus.lock().unwrap() = Some(server.bus.clone());
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe(json!({"topics": ["audio-level"]})).await;
    client
        .send(request(3, "set-meter-targets", big_targets("hw:CARD=B")))
        .await;
    timeout(WAIT, b_published)
        .await
        .expect("retarget 1 fenced and published B")
        .unwrap();
    // Once the server is idle, it holds B behind the reply it still owes.
    let _other = server.pass_twice_the_stall_limit(past).await;
    b_release.send(()).unwrap();
    client.partial_line().await;

    let to_c = json!({"targets": [{"input_id": "x", "device": "hw:CARD=C"}]});
    client.send(request(4, "set-meter-targets", to_c)).await;
    timeout(WAIT, c_published)
        .await
        .expect("retarget 2, read while reply 1 is written, fenced B and published C")
        .unwrap();
    c_release.send(()).unwrap();
    assert_eq!(client.recv().await["id"], 3, "reply 1");
    assert_eq!(client.recv().await["id"], 4, "reply 2");
    let level = client.expect("a level follows reply 2").await;
    assert_eq!(
        level["params"]["rms_db"][0], C_RMS,
        "a level retarget 2 fenced never follows its reply: {level}"
    );
}

/// B held behind retarget 3's reply, then `resubscribes` sent while that reply is
/// still the line in progress, each as `(id, topic, what its reply is)`. Returns
/// once the client has read retarget 3's reply and theirs, in order, with the two
/// connections that moved the server's clock kept open so their closes do not count.
async fn resubscribe_while_b_is_held(
    hydrates: bool,
    resubscribes: &[(u64, &str, &str)],
) -> (TestServer, Client, [Client; 2]) {
    let (past_tx, past) = oneshot::channel();
    let (to_b, b_published, b_release) = retarget(B_RMS);
    let probe = Arc::new(Probe {
        hydrates,
        past_stall_limit: hook(past_tx),
        retargets: Mutex::new(VecDeque::from([to_b])),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    *probe.meter_bus.lock().unwrap() = Some(server.bus.clone());
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe(json!({"topics": ["audio-level"]})).await;
    if hydrates {
        let first = client.expect("the subscription's hydration").await;
        assert_eq!(first["params"]["rms_db"][0], HYDRATION_RMS, "{first}");
    }
    client
        .send(request(3, "set-meter-targets", big_targets("hw:CARD=B")))
        .await;
    timeout(WAIT, b_published)
        .await
        .expect("the retarget fenced and published B")
        .unwrap();
    // Once the server is idle, it holds B behind the reply it still owes.
    let other = server.pass_twice_the_stall_limit(past).await;
    b_release.send(()).unwrap();
    client.partial_line().await;

    for (id, topic, _) in resubscribes {
        client
            .send(request(*id, "subscribe-events", json!({"topics": [topic]})))
            .await;
    }
    // Once it is idle again, it has read the resubscribes and queued their replies.
    let (past_tx, past) = oneshot::channel();
    *probe.past_stall_limit.lock().unwrap() = Some(past_tx);
    let again = server.pass_twice_the_stall_limit(past).await;
    assert_eq!(client.recv().await["id"], 3, "the retarget's reply");
    for (id, _, what) in resubscribes {
        assert_eq!(client.recv().await["id"], *id, "{what}");
    }
    (server, client, [other, again])
}

/// C1, a resubscribe: a held level is also checked against the subscription
/// when it would start. The client drops `audio-level` while retarget 1's reply
/// is still being written, so the level held behind that reply never starts:
/// the line after the resubscribe reply is the error the new topics ask for.
#[tokio::test]
async fn a_held_level_never_starts_once_a_resubscribe_dropped_audio_level() {
    let (server, mut client, _clock) =
        resubscribe_while_b_is_held(false, &[(5, "error", "the resubscribe reply")]).await;
    server.bus.publish(error_event("after".into()));
    let next = client.expect("the next line").await;
    assert_eq!(
        next["params"]["reason"], "after",
        "a level held before a resubscribe that dropped audio-level never starts: {next}"
    );
}

/// B is held behind retarget 3's reply, and `resubscribes` are sent while that
/// reply is still being written. The last subscription's hydration is the
/// meter's state now, so the level after it is the next one published, never B.
async fn a_held_level_never_follows_the_hydration_after(resubscribes: &[(u64, &str, &str)]) {
    let (server, mut client, _clock) = resubscribe_while_b_is_held(true, resubscribes).await;
    let hydration = client.expect("the new subscription's hydration").await;
    assert_eq!(
        hydration["params"]["rms_db"][0], HYDRATION_RMS,
        "{hydration}"
    );
    server.bus.publish(Event::audio_level(
        MeterOwner::Sidecar,
        None,
        &[NEXT_RMS],
        &[NEXT_RMS + 6.0],
    ));
    let next = client.expect("the next level").await;
    assert_eq!(
        next["params"]["rms_db"][0], NEXT_RMS,
        "a level held across a resubscribe never follows the new hydration: {next}"
    );
}

/// A held level never crosses a subscription the client ended: it drops
/// `audio-level`, then subscribes to it again.
#[tokio::test]
async fn a_held_level_never_follows_the_hydration_of_a_resubscribe_that_re_added_audio_level() {
    a_held_level_never_follows_the_hydration_after(&[
        (5, "error", "the resubscribe that dropped audio-level"),
        (6, "audio-level", "the resubscribe that re-added it"),
    ])
    .await;
}

/// Pins "drop on every successful resubscribe, matching base's replacement
/// semantics" (Opus st_01a24b4d N1). A resubscribe that keeps `audio-level` still
/// replaces the subscription, whose unread events base discards while hydrating
/// the new one, so B goes with it. A rule that kept the held level while the
/// topic stays subscribed would send B after the new hydration.
#[tokio::test]
async fn a_held_level_never_follows_the_hydration_of_a_resubscribe_that_kept_audio_level() {
    a_held_level_never_follows_the_hydration_after(&[(
        5,
        "audio-level",
        "the resubscribe that kept audio-level",
    )])
    .await;
}

/// Documents behaviour, does not endorse it (GPT st_01a24b4c HIGH). B stands for
/// a one-shot frame held behind retarget 3's reply, such as the `no_device` a
/// Stop publishes once. A resubscribe that keeps `audio-level` drops it with the
/// replaced subscription, as base drops a replaced subscription's unread events,
/// and this meter's hydration has nothing to give. With nothing published later,
/// the subscriber gets nothing more. A hydration (or its repayment) that
/// reproduces the last published state is the engine's retained-state path,
/// owned by the E3 lane, not this server.
#[tokio::test]
async fn a_one_shot_level_a_resubscribe_dropped_is_not_sent_when_the_hydration_is_empty() {
    let (_server, mut client, _clock) = resubscribe_while_b_is_held(
        false,
        &[(5, "audio-level", "the resubscribe that kept audio-level")],
    )
    .await;
    // The server reads a request only after the hydration before it, and answers
    // an unknown method itself, so its reply is next unless something came first.
    let barrier = client.call(7, "teleport", json!({})).await;
    assert_eq!(
        barrier["id"], 7,
        "nothing came before the barrier: {barrier}"
    );
    assert!(
        client.nothing_sent(),
        "nothing follows: the dropped one-shot level is not sent again"
    );
}

/// The order E3's owed-snapshot repayment depends on (Opus st_01a24b27, N3): the
/// server joins a subscriber to the ring before it asks the engine for its
/// hydration. A meter that refuses the hydration and publishes the owed reading
/// during that call therefore still reaches the subscriber.
#[tokio::test]
async fn a_level_the_meter_publishes_while_refusing_a_hydration_reaches_the_subscriber() {
    let repayment = Event::audio_level(
        MeterOwner::Sidecar,
        None,
        &[REPAID_RMS],
        &[REPAID_RMS + 6.0],
    );
    let probe = Arc::new(Probe {
        repayment: Mutex::new(Some(repayment)),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    *probe.meter_bus.lock().unwrap() = Some(server.bus.clone());
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe(json!({"topics": ["audio-level"]})).await;
    let repaid = client.expect("the repayment").await;
    assert_eq!(
        repaid["params"]["rms_db"][0], REPAID_RMS,
        "a level published while its hydration is refused reaches the subscriber: {repaid}"
    );
}

/// A request sent while a hydration is pending is read only once the hydration
/// returns, as in base, so its reply follows the hydration.
#[tokio::test]
async fn a_later_request_is_read_only_once_a_pending_hydration_returns() {
    let (hydrating_tx, hydrating) = oneshot::channel();
    let (hydrate, hydrate_rx) = oneshot::channel();
    let (past_tx, past) = oneshot::channel();
    let probe = Arc::new(Probe {
        hydrates: true,
        hydration_entered: hook(hydrating_tx),
        hydration_release: hook(hydrate_rx),
        past_stall_limit: hook(past_tx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe(json!({"topics": ["status", "audio-level"], "snapshot": true}))
        .await;
    assert_eq!(client.recv().await["params"]["snapshot"], true);
    timeout(WAIT, hydrating)
        .await
        .expect("fixture: the hydration is parked")
        .unwrap();
    client.send(set_bitrate(5)).await;
    let _other = server.pass_twice_the_stall_limit(past).await;
    assert_eq!(
        probe.bitrate_calls.load(Ordering::SeqCst),
        0,
        "a request sent while a hydration is pending is read only once it returns"
    );

    hydrate.send(()).unwrap();
    assert_eq!(
        client.recv().await["params"]["type"],
        "audio-level",
        "the hydration first"
    );
    assert_eq!(
        client.recv().await["id"],
        5,
        "then the later request's reply"
    );
}

/// After an upstream lag that cost no must-deliver frame, an authority subscriber
/// (here also subscribed to errors, every one of which it took) is resynced from
/// the cached cut, which carries the NEXT watermarks: nothing it represents is
/// delivered again, and live numbering continues at the cut + 1.
#[tokio::test]
async fn an_authority_resync_after_upstream_lag_resumes_exactly_after_its_cut() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe_authority(json!(["status", "error", "audio-level"]))
        .await;
    server.bus.publish(error_event("taken".into()));
    assert_eq!(client.recv().await["params"]["reason"], "taken");

    // Park the writer inside one line, then overrun the ring behind it.
    server.bus.publish(Event::audio_level(
        MeterOwner::Sidecar,
        Some("x".repeat(BIG)),
        &[-20.0],
        &[-14.0],
    ));
    client.partial_line().await;
    for _ in 0..=DEFAULT_BUS_CAPACITY {
        server
            .bus
            .publish_lifecycle(status(StreamState::Starting), None);
    }
    client.finish_line("the line in progress").await;

    const RESYNCED: &str =
        "a lagged subscriber that lost no must-deliver frame is resynced, not disconnected";
    let cut = client.expect(RESYNCED).await;
    assert_eq!(
        (&cut["params"]["snapshot"], &cut["params"]["state"]),
        (&json!(true), &json!("starting")),
        "a lagged authority subscriber is resynced from the cut: {cut}"
    );
    server
        .bus
        .publish_lifecycle(status(StreamState::Idle), None);
    let next = client.expect(RESYNCED).await;
    assert_eq!(
        next["params"]["state"], "idle",
        "the resync cut re-admitted a frame it already represents: {next}"
    );
    assert_eq!(
        next["params"]["seq"].as_u64(),
        cut["params"]["seq"].as_u64().map(|seq| seq + 1),
        "live numbering continues at the cut + 1"
    );
}

/// A must-deliver frame still in the ring when the lag is seen was not lost: the
/// authority subscriber gets the cut, then that frame, and keeps its connection.
#[tokio::test]
async fn an_owed_frame_still_in_the_ring_after_a_lag_is_delivered_not_a_reason_to_close() {
    const KEPT: &str = "an owed frame still in the ring after a lag keeps the connection open";
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe_authority(json!(["status", "error", "audio-level"]))
        .await;
    server.bus.publish(Event::audio_level(
        MeterOwner::Sidecar,
        Some("x".repeat(BIG)),
        &[-20.0],
        &[-14.0],
    ));
    client.partial_line().await;
    // One more item than the ring holds: the oldest lifecycle frame is lost, the
    // error, sent last, is still in the ring when the lag is seen.
    for _ in 0..DEFAULT_BUS_CAPACITY {
        server
            .bus
            .publish_lifecycle(status(StreamState::Starting), None);
    }
    server.bus.publish(error_event("kept".into()));
    client.finish_line("the line in progress").await;

    assert_eq!(
        client.expect(KEPT).await["params"]["snapshot"],
        true,
        "the cut"
    );
    assert_eq!(
        client.expect(KEPT).await["params"]["reason"],
        "kept",
        "{KEPT}"
    );
}

/// `Lagged` cannot say which topics were lost: an authority subscription that lost
/// a must-deliver frame upstream is closed instead of silently resumed.
#[tokio::test]
async fn an_authority_subscription_that_lags_past_a_must_deliver_frame_is_closed() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe_authority(json!(["status", "error"])).await;
    client.big_error_line(&server.bus).await;
    for lost in 0..=DEFAULT_BUS_CAPACITY {
        server.bus.publish(error_event(format!("lost {lost}")));
    }
    client.finish_line("the line in progress").await;

    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "the resync cut"
    );
    assert_eq!(
        client.line().await,
        None,
        "a subscriber that lost must-deliver frames upstream must be disconnected, not resumed"
    );
}

/// A lost must-deliver frame with no later frame of its topic left in the ring is
/// still caught: once the ring's items from before the lag are taken, the count
/// must add up. The last of them is an uncounted frame a resumed connection would
/// send.
#[tokio::test]
async fn an_authority_subscription_whose_lost_frame_has_no_successor_is_closed() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client
        .subscribe_authority(json!(["status", "error", "audio-level"]))
        .await;
    server.bus.publish(Event::audio_level(
        MeterOwner::Sidecar,
        Some("x".repeat(BIG)),
        &[-20.0],
        &[-14.0],
    ));
    client.partial_line().await;
    server.bus.publish(error_event("lost".into()));
    for _ in 0..DEFAULT_BUS_CAPACITY {
        server
            .bus
            .publish_lifecycle(status(StreamState::Starting), None);
    }
    server.bus.publish(Event::audio_level(
        MeterOwner::Sidecar,
        None,
        &[-20.0],
        &[-14.0],
    ));
    client.finish_line("the line in progress").await;

    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "the resync cut"
    );
    assert_eq!(
        client.line().await,
        None,
        "a lost must-deliver frame with no successor in the ring must still close the connection"
    );
}

/// The lag close is for authority subscriptions only (owner-confirmed scope): an
/// ordinary subscription that lost must-deliver frames resumes, as before.
#[tokio::test]
async fn an_ordinary_subscription_that_lags_past_must_deliver_frames_resumes() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    for lost in 0..=DEFAULT_BUS_CAPACITY {
        server.bus.publish(error_event(format!("lost {lost}")));
    }
    client.finish_line("the line in progress").await;

    let resumed = client
        .expect("an ordinary subscription keeps today's resume after a lag")
        .await;
    assert_eq!(resumed["params"]["reason"], "lost 1", "{resumed}");
}

/// Replacing a subscription would drop a must-deliver frame it has not read yet,
/// so the server closes the connection instead, after the line in progress.
#[tokio::test]
async fn a_resubscribe_that_would_drop_an_unread_must_deliver_frame_closes_the_connection() {
    let (receipt, rejected) = stop_delivery_trace::observe(
        "cerastream_ipc::server::requests",
        "resubscribe would drop an unread must-deliver event; closing connection",
    );
    let server = TestServer::spawn_traced(
        IpcServer::with_default_handshake(Arc::new(Probe::default())),
        one_real_worker,
        Some(receipt),
    )
    .await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe_authority(json!(["status", "error"])).await;
    client.big_error_line(&server.bus).await;
    server.bus.publish(error_event("unread".into()));
    let again = json!({"topics": ["status", "error"], "snapshot": true, "authority": true});
    client.send(request(3, "subscribe-events", again)).await;

    timeout(WAIT, async {
        rejected.await.expect("the server traces the rejection");
        client.finish_line("the line in progress").await;
    })
    .await
    .expect("the server rejects the resubscribe before the blocked line drains");
    assert_eq!(
        client.line().await,
        None,
        "a resubscribe that would drop an unread must-deliver frame must close the connection"
    );
}

/// A lag that closes an authority subscription drains like EOF: a request already
/// in flight still gets its reply before the connection closes, when it returns
/// within the drain limit. Real time: the drain limit is far longer than the reply.
#[tokio::test]
async fn a_request_in_flight_when_a_lag_closes_the_connection_still_gets_its_reply() {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let probe = Arc::new(Probe {
        bitrate_entered: hook(entered_tx),
        bitrate_release: hook(release_rx),
        ..Probe::default()
    });
    let server =
        TestServer::spawn_with(IpcServer::with_default_handshake(probe), one_real_worker).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe_authority(json!(["status", "error"])).await;
    client.big_error_line(&server.bus).await;
    client.send(set_bitrate(5)).await;
    timeout(WAIT, entered)
        .await
        .expect("fixture: the request is in flight")
        .unwrap();
    for lost in 0..=DEFAULT_BUS_CAPACITY {
        server.bus.publish(error_event(format!("lost {lost}")));
    }
    client.finish_line("the line in progress").await;
    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "the resync cut"
    );

    let _ = release.send(());
    let reply = client
        .expect("a request in flight when a lag closes the connection still gets its reply")
        .await;
    assert_eq!(reply["id"], 5, "{reply}");
    assert_eq!(client.line().await, None, "then the connection closes");
}

/// The drain after a lag close is bounded: with a request parked in the engine, the
/// connection still ends with EOF once the close deadline passes, so a client that
/// reads normally always gets the EOF that tells it to reconnect and reconcile.
#[tokio::test]
async fn a_lag_close_with_a_request_parked_still_ends_within_the_drain_limit() {
    let (entered_tx, entered) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let probe = Arc::new(Probe {
        bitrate_entered: hook(entered_tx),
        bitrate_release: hook(release_rx),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe_authority(json!(["status", "error"])).await;
    client.big_error_line(&server.bus).await;
    client.send(set_bitrate(5)).await;
    timeout(WAIT, entered)
        .await
        .expect("fixture: the request is in flight")
        .unwrap();
    for lost in 0..=DEFAULT_BUS_CAPACITY {
        server.bus.publish(error_event(format!("lost {lost}")));
    }
    client.finish_line("the line in progress").await;
    assert_eq!(
        client.recv().await["params"]["snapshot"],
        true,
        "the resync cut"
    );

    let mut rest = String::new();
    let read = timeout(WAIT, client.reader.read_line(&mut rest))
        .await
        .expect("a lag close with a request parked must still end with EOF within the drain limit")
        .expect("read");
    assert_eq!(read, 0, "no line for the parked request: {rest}");
}

/// Repeated topics are tracked once: an authority subscriber that asked for
/// `error` twice and took every error frame keeps its connection when it
/// subscribes again.
#[tokio::test]
async fn repeated_topics_do_not_make_a_complete_subscriber_look_short() {
    let server = plain_server().await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    let topics = json!(["status", "error", "error"]);
    client.subscribe_authority(topics.clone()).await;
    server.bus.publish(error_event("taken".into()));
    assert_eq!(client.recv().await["params"]["reason"], "taken");

    let again = json!({"topics": topics, "snapshot": true, "authority": true});
    client.send(request(3, "subscribe-events", again)).await;
    let reply = client
        .expect("a resubscribe with repeated topics that took every frame must not be closed")
        .await;
    assert_eq!(reply["id"], 3, "{reply}");
}

/// A half-closed peer gets the output it is owed and nothing new: an event in the
/// ring starts no line once the close is seen.
#[tokio::test]
async fn a_half_closed_peer_gets_no_new_event_line_after_its_owed_output() {
    let (receipt, half_closed) = stop_delivery_trace::observe(
        "cerastream_ipc::server::connection",
        "peer closed its write side",
    );
    let server = TestServer::spawn_traced(
        IpcServer::with_default_handshake(Arc::new(Probe::default())),
        one_real_worker,
        Some(receipt),
    )
    .await;
    server.bus.initialize_lifecycle();
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.mid_line(&server.bus).await;
    client.writer.shutdown().await.unwrap();
    server.bus.publish(error_event("after".into()));

    timeout(WAIT, async {
        half_closed.await.expect("the server traces the half-close");
        client.finish_line("the line in progress").await;
    })
    .await
    .expect("the server sees EOF before the blocked line drains");
    assert_eq!(
        client.line().await,
        None,
        "a half-closed peer gets no new event line after its owed output"
    );
}

fn switch(id: u64, input: &str) -> Value {
    request(id, "switch-input", json!({"input_id": input}))
}

/// A picture can take seconds to start. The connection that asked for it must still get a
/// newer choice and a Stop through, and it still gets its own answer.
#[tokio::test]
async fn a_newer_choice_and_a_stop_overtake_a_switch_that_waits_for_its_picture() {
    let (release, released) = oneshot::channel();
    let probe = Arc::new(Probe {
        switch_waits: Some("a"),
        switch_release: hook(released),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe)).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    for line in [switch(2, "a"), switch(3, "camera"), stop(4)] {
        client.send(line).await;
    }
    for id in [3, 4] {
        let reply = client.expect("served past the waiting switch").await;
        assert_eq!(reply["id"], id, "{reply}");
    }
    release.send(()).unwrap();
    let reply = client.recv().await;
    assert_eq!(
        (&reply["id"], &reply["result"]["active_input"]),
        (&json!(2), &json!("a"))
    );
}

/// Any other switch keeps its connection until it is answered, as before. A picture that
/// another connection waits for changes nothing about that.
#[tokio::test]
async fn a_switch_that_waits_for_no_picture_is_answered_before_the_next_request_runs() {
    let (release, released) = oneshot::channel();
    let (entered, switching) = oneshot::channel();
    let probe = Arc::new(Probe {
        switch_waits: Some("a"),
        switch_entered: hook(entered),
        switch_release: hook(released),
        ..Probe::default()
    });
    let server = TestServer::spawn(IpcServer::with_default_handshake(probe.clone())).await;
    let mut client = Client::connect(&server.path).await;
    client.hello().await;
    client.subscribe(json!({"topics": ["error"]})).await;
    client.send(switch(3, "camera")).await;
    client.send(set_bitrate(4)).await;
    timeout(WAIT, switching).await.unwrap().unwrap();
    // The connection goes round once more with the next request already sent.
    server.bus.publish(error_event("a turn of the loop".into()));
    let event = client.recv().await;
    assert_eq!(event["params"]["type"], "error", "{event}");
    assert_eq!(probe.bitrate_calls.load(Ordering::SeqCst), 0);
    release.send(()).unwrap();
    for id in [3, 4] {
        let reply = client.recv().await;
        assert_eq!(reply["id"], id, "{reply}");
    }
}
