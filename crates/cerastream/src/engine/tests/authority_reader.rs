//! W3 and the proof behind it: the authority snapshot an IPC worker serves never
//! takes `inner`, and an encode sample is served only while no state change or
//! claim has revoked the proof it was taken through.

use std::sync::atomic::AtomicUsize;

use cerastream_ipc::bus::DEFAULT_BUS_CAPACITY;
use cerastream_ipc::error::{ProcessErrorCode, ProcessErrorSource};
use cerastream_ipc::events::EventEnvelope;
use cerastream_ipc::MeterOwner;

use super::*;
use crate::engine::lifecycle::LiveProof;

const WAIT: Duration = Duration::from_secs(5);
/// Far larger than the host's default AF_UNIX send buffer, so the server's
/// writer stays inside such a line until the client reads on.
const BIG: usize = 2 * 1024 * 1024;

fn engine() -> Arc<Engine> {
    gstreamer::init().unwrap();
    Arc::new(Engine::new(Config::default(), HardwareKind::Generic))
}

/// Healthy fake sessions over `transport`, whose produced-frame count (4 to begin
/// with) the test drives.
fn encode_factory(engine: &Engine, transport: Arc<dyn Transport>) -> Arc<AtomicU64> {
    let produced = Arc::new(AtomicU64::new(4));
    let counter = Arc::clone(&produced);
    engine.set_test_session_factory(Arc::new(move || {
        let liveness = Arc::new(FrameLiveness::new(u64::MAX, 0));
        liveness.record(0);
        liveness.record(1);
        Ok(Session::fake_with_gate(
            Arc::clone(&transport),
            Arc::clone(&counter),
            liveness,
        ))
    }));
    produced
}

fn healthy() -> Arc<dyn Transport> {
    Arc::new(BuildTransport { fail: false })
}

/// The real engine's server on a runtime of its own thread with exactly one
/// worker and no run loop (its ticks take `inner`): a call that blocks that
/// worker stalls every connection, whichever thread last drove I/O.
fn one_worker_server(engine: &Arc<Engine>) -> Server {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("cs-w3-{}-{n}.sock", std::process::id()));
    let (bound, ready) = mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (engine, at) = (Arc::clone(engine), path.clone());
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("one-worker runtime");
        runtime.block_on(async move {
            let server = IpcServer::with_default_handshake(engine.clone());
            engine.set_bus(server.event_bus());
            let serve = tokio::spawn(server.serve(bind_at(&at).expect("bind control socket")));
            bound.send(()).expect("the test waits for the bind");
            let _ = stopped.await;
            serve.abort();
        });
    });
    ready
        .recv_timeout(WAIT)
        .expect("the server bound its socket");
    // Dropping the server aborts this task, which drops `stop` and ends the runtime.
    let task = tokio::spawn(async move {
        let _stop = stop;
        std::future::pending::<std::io::Result<()>>().await
    });
    Server { path, task }
}

struct HeldInner {
    release: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HeldInner {
    fn hold(engine: &Arc<Engine>) -> Self {
        let (held, is_held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let engine = Arc::clone(engine);
        let thread = std::thread::spawn(move || {
            let _inner = engine.inner.lock();
            held.send(()).expect("the test waits for the hold");
            let _ = released.recv();
        });
        is_held
            .recv_timeout(WAIT)
            .expect("a plain thread holds inner");
        Self {
            release,
            thread: Some(thread),
        }
    }
}

impl Drop for HeldInner {
    fn drop(&mut self) {
        let _ = self.release.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn big_error() -> Event {
    Event::Error {
        seq: 0,
        code: ProcessErrorCode::CaptureVideoError,
        source: ProcessErrorSource::Engine,
        reason: Some("x".repeat(BIG)),
        selected: false,
        capture_cause: None,
    }
}

/// The first bytes of a line the server started on this socket and cannot
/// finish until the client reads on.
async fn partial_line(peer: &mut Peer) {
    let buffered = timeout(WAIT, peer.read.fill_buf())
        .await
        .expect("the server started the line")
        .expect("read");
    assert!(!buffered.is_empty(), "EOF instead of a line");
    assert!(
        !buffered.contains(&b'\n'),
        "the line must still be in progress"
    );
}

async fn finish_line(peer: &mut Peer, what: &str) {
    let mut rest = String::new();
    let read = timeout(WAIT, peer.read.read_line(&mut rest))
        .await
        .unwrap_or_else(|_| panic!("{what}: read timed out"));
    assert!(
        read.is_ok() && rest.len() > BIG && rest.ends_with('\n'),
        "{what}: {read:?}"
    );
}

/// A fresh connection whose `hello` was answered within one bounded wait. The
/// caller keeps it open: closing a connection calls into the engine, which takes
/// `inner` on the worker.
async fn hello_answered(server: &Server) -> Option<(BufReader<OwnedReadHalf>, OwnedWriteHalf)> {
    let hello = async {
        let (read, mut write) = UnixStream::connect(&server.path).await.ok()?.into_split();
        let request = json!({"jsonrpc":"2.0","id":1,"method":"hello",
            "params":{"protocol":"cerastream-ipc/1","client":"w3-test"}});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .ok()?;
        let mut read = BufReader::new(read);
        let mut line = String::new();
        read.read_line(&mut line).await.ok()?;
        line.contains("cerastream-ipc/1").then_some((read, write))
    };
    timeout(WAIT, hello).await.ok().flatten()
}

fn has_encode(snapshot: &EventEnvelope) -> bool {
    matches!(
        snapshot.params,
        Event::Status {
            active_encode: Some(_),
            ..
        }
    )
}

fn park_reader_after_first_check(engine: &Engine) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, parked) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    *engine.runner.seams.after_epoch_check.lock() = Some((entered, resumed));
    (parked, resume)
}

fn read_on_a_plain_thread(engine: &Arc<Engine>) -> std::thread::JoinHandle<Option<EventEnvelope>> {
    let engine = Arc::clone(engine);
    let bus = engine.bus.get().expect("a bus").clone();
    std::thread::spawn(move || engine.read_authority_snapshot(&bus))
}

/// Strong handles on the live graph's shared state, as its retirement slot keeps
/// them while the graph releases natively.
type RetainedGraph = (
    Arc<AtomicU64>,
    Arc<parking_lot::Mutex<Option<String>>>,
    Arc<FrameLiveness>,
    gstreamer::Pipeline,
);

fn retained_graph(engine: &Engine) -> RetainedGraph {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live graph");
    (
        Arc::clone(&session.produced),
        Arc::clone(&session.input_codec),
        Arc::clone(&session.liveness),
        session.pipeline.clone(),
    )
}

fn cut_proof(engine: &Engine) -> Arc<LiveProof> {
    let (_, proof) = engine
        .bus
        .get()
        .expect("a bus")
        .authority_cut()
        .expect("a cut");
    proof
        .expect("the cut carries a proof")
        .downcast::<LiveProof>()
        .expect("the engine's proof")
}

/// W3 (b), the real engine. An authority subscriber's line is blocked on its
/// socket and it resubscribes in the same mode, so the server asks for the
/// snapshot at once (pinned at the IPC level by W3 (a)). With `inner` held by a
/// plain thread and one worker, a reader that took `inner` would block that
/// worker and a fresh connection's `hello` would go unanswered. The reader takes
/// only the cut: the `hello` is answered, then the older line, the resubscribe
/// reply and its snapshot arrive, the snapshot carrying the encode sampled
/// meanwhile, all with `inner` still held.
#[tokio::test]
async fn w3_an_authority_resubscribe_behind_a_blocked_line_never_waits_for_inner() {
    let engine = engine();
    let produced = encode_factory(&engine, healthy());
    let server = one_worker_server(&engine);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, initial) = observe(&server).await;
    assert_eq!(
        initial["active_encode"]["frames_emitted"], 4,
        "fixture: the reader samples the live owner: {initial}"
    );
    produced.store(9, Ordering::SeqCst);
    let (read_tx, read) = mpsc::channel();
    *engine.runner.seams.authority_read.lock() = Some(read_tx);

    let held = HeldInner::hold(&engine);
    engine.bus.get().expect("a bus").publish(big_error());
    partial_line(&mut observer).await;
    observer
        .send(
            "subscribe-events",
            json!({"topics":AUTHORITY,"snapshot":true,"authority":true}),
        )
        .await;
    read.recv_timeout(WAIT)
        .expect("the resubscribe asks for its snapshot while its older line is blocked");
    let fresh = hello_answered(&server).await;
    assert!(
        fresh.is_some(),
        "a fresh connection's hello is answered while inner is held"
    );

    finish_line(&mut observer, "the older line").await;
    let reply = observer.next().await;
    assert_eq!(reply["id"], observer.last, "the resubscribe reply: {reply}");
    let snapshot = observer.next().await["params"].clone();
    assert_eq!(snapshot["snapshot"], true, "its snapshot: {snapshot}");
    assert_view(&snapshot, "streaming", Some(&id), false);
    assert_eq!(
        snapshot["active_encode"]["frames_emitted"], 9,
        "the encode is sampled fresh without inner: {snapshot}"
    );
    drop(held);
    drop(fresh);
    operator.call("stop", Value::Null).await;
}

/// The stage C plan's lag witness, with `inner` held. An authority subscriber's
/// line is blocked on its socket and the ring overruns behind it with events it
/// does not take, so it loses no must-deliver frame and is resynced through the
/// same reader. With `inner` held by a plain thread and one worker, that resync
/// arrives anyway, carrying the encode sampled meanwhile.
#[tokio::test]
async fn w3_an_authority_lag_resync_behind_a_held_inner_never_waits_for_it() {
    let engine = engine();
    let produced = encode_factory(&engine, healthy());
    let server = one_worker_server(&engine);
    let mut operator = Peer::connect(&server).await;
    let id = start_scoped(&mut operator).await;
    let (mut observer, _) = observe(&server).await;
    produced.store(9, Ordering::SeqCst);

    let held = HeldInner::hold(&engine);
    let bus = engine.bus.get().expect("a bus");
    bus.publish(big_error());
    partial_line(&mut observer).await;
    for _ in 0..=DEFAULT_BUS_CAPACITY {
        bus.publish(Event::audio_level(
            MeterOwner::Sidecar,
            None,
            &[-20.0],
            &[-14.0],
        ));
    }
    finish_line(&mut observer, "the older line").await;
    let resync = timeout(WAIT, observer.next_with_timeout(WAIT * 2))
        .await
        .expect("the lagged subscriber is resynced while inner is held")["params"]
        .clone();
    assert_eq!(resync["snapshot"], true, "a resync cut: {resync}");
    assert_view(&resync, "streaming", Some(&id), false);
    assert_eq!(
        resync["active_encode"]["frames_emitted"], 9,
        "the resync's encode is sampled fresh without inner: {resync}"
    );
    drop(held);
    operator.call("stop", Value::Null).await;
}

/// W3, revocation. The reader passed its first epoch check; then a quiet
/// transition lands before it samples: an ordinary change's `retire_session`
/// projects Idle and publishes nothing, so the cut still reads streaming. The
/// outgoing graph lives on in retirement and still answers, so only the second
/// check can discard the sample.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w3_a_quiet_retirement_after_the_first_epoch_check_discards_the_sample() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
    let bus = engine.bus.get().expect("a bus").clone();
    assert!(
        has_encode(&engine.read_authority_snapshot(&bus).expect("a cut")),
        "fixture: the reader samples the live owner"
    );
    let graph = retained_graph(&engine);

    let (parked, resume) = park_reader_after_first_check(&engine);
    let reader = read_on_a_plain_thread(&engine);
    parked
        .recv_timeout(WAIT)
        .expect("the reader passed its first epoch check");
    engine.retire_session();
    resume.send(()).expect("the reader is parked");
    let served = reader.join().expect("the reader").expect("a cut");

    let Event::Status { state, .. } = &served.params else {
        panic!("a status cut: {served:?}");
    };
    assert_eq!(
        *state,
        StreamState::Streaming,
        "fixture: the quiet transition published nothing"
    );
    assert!(
        !has_encode(&served),
        "a sample a quiet transition revoked while it was taken is never served"
    );
    drop(graph);
}

/// A transport whose `stop`, the last step of a session's teardown, reports and
/// then waits for the test.
struct HeldStop {
    stopping: parking_lot::Mutex<Option<mpsc::Sender<()>>>,
    release: parking_lot::Mutex<Option<mpsc::Receiver<()>>>,
}

impl Transport for HeldStop {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {
        let stopping = self.stopping.lock().take();
        if let Some(stopping) = stopping {
            let _ = stopping.send(());
        }
        let release = self.release.lock().take();
        if let Some(release) = release {
            let _ = release.recv_timeout(WAIT);
        }
    }
}

/// E1: shutdown writes Stopping through the one state writer, so the proof the
/// cut still carries (shutdown publishes nothing) is revoked before the graph's
/// teardown runs: a snapshot read while that teardown is held serves the cut,
/// never the dying graph's encode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_shutdown_revokes_the_live_proof_before_its_teardown_runs() {
    let engine = engine();
    let (stopping_tx, stopping) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    encode_factory(
        &engine,
        Arc::new(HeldStop {
            stopping: parking_lot::Mutex::new(Some(stopping_tx)),
            release: parking_lot::Mutex::new(Some(release_rx)),
        }),
    );
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_legacy(&server, &mut operator).await;
    let bus = engine.bus.get().expect("a bus").clone();
    assert!(
        has_encode(&engine.read_authority_snapshot(&bus).expect("a cut")),
        "fixture: the reader samples the live owner"
    );

    let shutdown = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.shutdown().await }
    });
    stopping
        .recv_timeout(WAIT)
        .expect("shutdown reached the graph's teardown");
    let served = engine.read_authority_snapshot(&bus).expect("a cut");
    release.send(()).expect("the teardown waits");
    timeout(WAIT, shutdown)
        .await
        .expect("shutdown completes once its teardown is released")
        .expect("shutdown");

    let Event::Status { state, .. } = &served.params else {
        panic!("a status cut: {served:?}");
    };
    assert_eq!(
        *state,
        StreamState::Streaming,
        "fixture: shutdown's teardown publishes nothing"
    );
    assert!(
        !has_encode(&served),
        "a graph shutdown is tearing down is never served as the live owner"
    );
}

/// The recovery claim (`internal_transition.rs`) revokes a proof a reader
/// already checked: the reader parked after its first epoch check, the claim
/// lands, and the sample of the still-running graph is discarded, because a
/// change is now in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_claim_revokes_a_proof_a_reader_already_checked() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;

    let (parked, resume) = park_reader_after_first_check(&engine);
    let reader = read_on_a_plain_thread(&engine);
    parked
        .recv_timeout(WAIT)
        .expect("the reader passed its first epoch check");
    let lifecycle = engine.lifecycle.lock().await;
    request_transition(&engine, TransitionKind::Suspend);
    until(&mut observer, |frame| {
        frame["capture_transition_active"] == true
    })
    .await;
    resume.send(()).expect("the reader is parked");
    let served = reader.join().expect("the reader").expect("a cut");

    assert!(
        !has_encode(&served),
        "a sample taken across a change claim is never served"
    );
    drop(lifecycle);
    operator.call("stop", Value::Null).await;
}

/// Structural: the one state writer revokes every proof on a change of state
/// value and on nothing else, inspected on the token itself. The reader-level
/// oracle for the same rule is the next test.
#[tokio::test]
async fn the_state_writer_revokes_a_proof_only_on_a_change_of_state_value() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
    let proof = cut_proof(&engine);
    {
        let mut inner = engine.inner.lock();
        inner.write_state(StreamState::Streaming);
        assert!(proof.current(), "rewriting the same state revokes nothing");
        inner.write_state(StreamState::Stopping);
        assert!(
            !proof.current(),
            "a change of state value revokes the proof"
        );
        inner.write_state(StreamState::Streaming);
    }
    operator.call("stop", Value::Null).await;
}

/// The state writer's revocation as the real reader sees it. A reader parked
/// after its first check still serves its sample across a rewrite of the same
/// state, and discards it across the first change of state value alone: it
/// resumes before the state is written back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parked_reader_keeps_its_sample_across_a_same_state_write_and_drops_it_across_a_change() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;

    let (parked, resume) = park_reader_after_first_check(&engine);
    let reader = read_on_a_plain_thread(&engine);
    parked
        .recv_timeout(WAIT)
        .expect("the reader passed its first epoch check");
    engine.inner.lock().write_state(StreamState::Streaming);
    resume.send(()).expect("the reader is parked");
    let served = reader.join().expect("the reader").expect("a cut");
    assert!(
        has_encode(&served),
        "a rewrite of the same state never discards a sample"
    );

    let (parked, resume) = park_reader_after_first_check(&engine);
    let reader = read_on_a_plain_thread(&engine);
    parked
        .recv_timeout(WAIT)
        .expect("the reader passed its first epoch check");
    engine.inner.lock().write_state(StreamState::Stopping);
    resume.send(()).expect("the reader is parked");
    let served = reader.join().expect("the reader").expect("a cut");
    assert!(
        !has_encode(&served),
        "a change of state value discards a sample taken across it"
    );
    engine.inner.lock().write_state(StreamState::Streaming);
    operator.call("stop", Value::Null).await;
}

/// The authority tick on unchanged inputs: the cut keeps the very proof it
/// carried and no frame is numbered, so the tick allocates no new proof or cut.
/// (The Bus's own cut identity is pinned, structurally, in `bus::lifecycle`.)
#[tokio::test]
async fn the_authority_tick_on_unchanged_inputs_keeps_the_cuts_proof_and_numbering() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
    let bus = engine.bus.get().expect("a bus").clone();
    let (before, _) = bus.authority_cut().expect("a cut");
    let proof = cut_proof(&engine);

    engine.authority_tick();
    engine.authority_tick();
    let (after, _) = bus.authority_cut().expect("a cut");
    assert!(
        Arc::ptr_eq(&proof, &cut_proof(&engine)),
        "a tick on unchanged inputs allocates no new proof"
    );
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "a tick on unchanged inputs leaves the cut, numbering included, as it was"
    );
    operator.call("stop", Value::Null).await;
}

/// The fields only `inner` holds reach the reader through the proof's template,
/// which the real liveness heartbeat refreshes. An in-place switch rotates no
/// owner, generation or epoch, so until that heartbeat the reader still serves
/// the input it last saw.
#[tokio::test]
async fn the_proof_template_follows_an_encode_rebuilt_under_inner() {
    let mut engine = engine();
    // As `skip_to_live.rs` does: the engine has run past one heartbeat interval.
    Arc::get_mut(&mut engine).expect("not yet shared").origin = std::time::Instant::now()
        .checked_sub(Duration::from_secs(3))
        .unwrap();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;
    let bus = engine.bus.get().expect("a bus").clone();
    let input = |engine: &Engine| {
        let snapshot = engine.read_authority_snapshot(&bus).expect("a cut");
        let Event::Status {
            active_encode: Some(encode),
            ..
        } = &snapshot.params
        else {
            panic!("a live cut with an encode: {snapshot:?}");
        };
        encode.active_input.clone()
    };
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .expect("a live graph")
        .active = "switched".into();
    assert_ne!(
        input(&engine).as_deref(),
        Some("switched"),
        "fixture: an in-place switch alone does not reach the reader"
    );

    engine.liveness_status_tick();
    assert_eq!(
        input(&engine).as_deref(),
        Some("switched"),
        "the template carries the input the heartbeat last saw"
    );
    operator.call("stop", Value::Null).await;
}

/// The change-config claim (stage B S4's `config_change.rs:205`) revokes a proof
/// a reader already checked, as the recovery claim does. S4's `CLAIM_HELD`
/// barrier holds the Apply right after its claim and the claim's publication,
/// before it takes lifecycle, so its teardown (which would revoke on its own)
/// has not run when the reader resumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_config_claim_revokes_a_proof_a_reader_already_checked() {
    let engine = engine();
    encode_factory(&engine, healthy());
    let server = Server::new(Arc::clone(&engine));
    let mut operator = Peer::connect(&server).await;
    start_scoped(&mut operator).await;

    let (parked, resume) = park_reader_after_first_check(&engine);
    let reader = read_on_a_plain_thread(&engine);
    parked
        .recv_timeout(WAIT)
        .expect("the reader passed its first epoch check");
    let (entered, at_claim) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    crate::engine::config_change::CLAIM_HELD
        .lock()
        .push((Arc::as_ptr(&engine) as usize, (entered, held)));
    operator
        .send("change-config", json!({"resolution":"1280x720"}))
        .await;
    timeout(WAIT, at_claim)
        .await
        .expect("the Apply claimed and is held right after publishing its claim")
        .unwrap();
    resume.send(()).expect("the reader is parked");
    let served = reader.join().expect("the reader").expect("a cut");

    assert!(
        !has_encode(&served),
        "a sample taken across a change claim is never served"
    );
    release.send(()).expect("the Apply is held at its claim");
    let reply = operator.next().await;
    assert!(reply.get("result").is_some(), "{reply}");
    operator.call("stop", Value::Null).await;
}
