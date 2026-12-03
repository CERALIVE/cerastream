use super::*;
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc;

const BOUND: Duration = Duration::from_secs(15);

#[path = "session_retirement/owners.rs"]
mod owners;
#[path = "session_retirement/recovery.rs"]
mod recovery;

struct SocketTransport(Mutex<Option<UdpSocket>>);

impl Transport for SocketTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        Ok(bytes.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {
        self.0.lock().take();
    }
}

#[derive(Default)]
struct Wedges {
    releases: Vec<mpsc::Sender<()>>,
    entered: Vec<mpsc::Receiver<PathBuf>>,
    finalized: Vec<mpsc::Receiver<()>>,
    graphs: Vec<gst::glib::WeakRef<gst::Pipeline>>,
    sockets: Vec<PathBuf>,
}

impl Wedges {
    fn socket(&mut self) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        self.sockets
            .push(std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd())).unwrap());
        socket
    }

    fn build(&mut self) -> Session {
        let transport = Arc::new(SocketTransport(Mutex::new(Some(self.socket()))));
        let session = Session::fake_passthrough(transport);
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let sink = gstreamer_app::AppSink::builder()
            .sync(false)
            .async_(false)
            .build();
        session
            .pipeline
            .add_many([&source, sink.upcast_ref()])
            .unwrap();
        source.link(&sink).unwrap();
        let (release, wait) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let gate = Mutex::new(Some(wait));
        let socket = self.socket();
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _ = &socket;
                    let _sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let wait = gate.lock().take();
                    if let Some(wait) = wait {
                        entered
                            .send(std::fs::read_link("/proc/thread-self").unwrap())
                            .unwrap();
                        let _ = wait.recv();
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        // The fake session's unparented program sink skips EOS; NULL still executes
        // against a real running graph and must join this blocked streaming task.
        let (tx, rx) = mpsc::channel();
        session.pipeline.add_weak_ref_notify(move || {
            let _ = tx.send(());
        });
        self.releases.push(release);
        self.entered.push(ready);
        self.finalized.push(rx);
        self.graphs.push(session.pipeline.downgrade());
        session
    }

    fn observe(&self) -> (usize, usize) {
        let graphs = self
            .graphs
            .iter()
            .filter(|graph| graph.upgrade().is_some())
            .count();
        let sockets = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter(|target| self.sockets.contains(target))
            .count();
        eprintln!(
            "session-wedge built={} graphs={graphs} sockets={sockets}",
            self.graphs.len()
        );
        (graphs, sockets)
    }

    fn entered(&self) {
        let task = self
            .entered
            .last()
            .unwrap()
            .recv_timeout(BOUND)
            .expect("real callback entered");
        let task = PathBuf::from("/proc").join(task);
        eprintln!(
            "session-wedge task={} wchan={}",
            std::fs::read_to_string(task.join("comm")).unwrap().trim(),
            std::fs::read_to_string(task.join("wchan")).unwrap().trim()
        );
    }
}

struct Fixture {
    engine: Arc<Engine>,
    wedges: Arc<Mutex<Wedges>>,
}

impl Fixture {
    async fn new() -> Self {
        Self::new_at(0).await
    }

    async fn new_at(wedge_at: usize) -> Self {
        gst::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        engine.set_change_deadlines(fast_deadlines());
        let wedges = Arc::new(Mutex::new(Wedges::default()));
        let build = Arc::clone(&wedges);
        let sequence = AtomicUsize::new(0);
        engine.set_test_session_factory(Arc::new(move || {
            let n = sequence.fetch_add(1, Ordering::SeqCst);
            if n >= wedge_at {
                return Ok(build.lock().build());
            }
            let transport = Arc::new(SocketTransport(Mutex::new(None)));
            let produced = Arc::new(AtomicU64::new(if n == 0 { GATE_MIN_FRAMES } else { 0 }));
            let liveness = Arc::new(FrameLiveness::new(0, 0));
            for tick in 0..GATE_MIN_FRAMES {
                liveness.record(tick);
            }
            Ok(Session::fake_with_gate(transport, produced, liveness))
        }));
        let fixture = Self { engine, wedges };
        fixture.engine.start(start_params()).await.unwrap();
        if wedge_at == 0 {
            fixture.wedges.lock().entered();
        }
        fixture.engine.force_known_good(start_params());
        fixture
    }

    async fn change(&self) {
        let result = self.engine.change_config(delta_720p()).await.unwrap();
        assert_eq!(result.phase, ConfigChangePhase::RollbackFailed);
        assert_eq!(result.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    }

    async fn cleanup(&self) {
        self.wedges.lock().releases.clear();
        if let Err(error) = self.engine.stop(None).await {
            assert!(matches!(error, EngineError::StopRetiring(_)), "{error}");
        }
        {
            let wedges = self.wedges.lock();
            for done in &wedges.finalized {
                done.recv_timeout(BOUND).expect("graph finalized");
            }
            assert_eq!(
                wedges.observe(),
                (0, 0),
                "all real fixture resources reclaimed"
            );
        }
        reap(&self.engine).await;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.wedges.lock().releases.clear();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_config_timeout_keeps_one_resource_owner() {
    // Given a session with a genuinely blocked native streaming callback.
    let fixture = Fixture::new().await;
    let mut costs = Vec::new();
    // When independent RPC cycles try to replace it without releasing the gate.
    for cycle in 0..3 {
        if fixture.engine.inner.lock().session.is_some() {
            fixture.change().await;
        } else {
            assert!(matches!(
                fixture.engine.change_config(delta_720p()).await,
                Err(EngineError::NotStreaming)
            ));
        }
        costs.push(fixture.wedges.lock().observe());
        if cycle < 2 {
            match fixture.engine.start(start_params()).await {
                Ok(_) => fixture.wedges.lock().entered(),
                Err(EngineError::AlreadyStreaming) => (),
                other => panic!("unexpected admission: {other:?}"),
            }
        }
    }
    fixture.cleanup().await;
    // Then ownership is globally bounded, not one detached graph per request.
    assert!(
        costs.iter().all(|cost| *cost == (1, 2)),
        "unbounded session resources: {costs:?}"
    );
}

async fn reap(engine: &Engine) {
    tokio::time::timeout(BOUND, async {
        loop {
            engine.session_retirement_tick();
            if engine.inner.lock().retiring.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("retirement reaped by supervision");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_after_config_timeout_is_already_streaming() {
    // Given a timed-out retirement whose resources are still demonstrably live.
    let fixture = Fixture::new().await;
    fixture.change().await;
    assert_eq!(fixture.wedges.lock().observe(), (1, 2));
    // When the next independent start is issued after change-config returned.
    let second = fixture.engine.start(start_params()).await;
    eprintln!("session-wedge next-start={second:?}");
    fixture.cleanup().await;
    // Then the existing busy contract covers outstanding ownership, too.
    assert!(
        matches!(second, Err(EngineError::AlreadyStreaming)),
        "fail-open start: {second:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_demand_cannot_rebuild_during_session_retirement() {
    // Given active preview demand on the retiring session.
    let fixture = Fixture::new().await;
    let builds = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&builds);
    fixture
        .engine
        .preview_leg
        .set_idle_builder(Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            super::super::IdleBuildOutcome::Failed(super::super::PreviewSourceFailure::DeviceBusy)
        }));
    fixture
        .engine
        .preview_leg_control()
        .activate(Some("camera"));
    // When teardown expires and preview clients keep requesting different sources.
    fixture.change().await;
    for _ in 0..20 {
        fixture
            .engine
            .preview_leg_control()
            .activate(Some("other-camera"));
    }
    let replacements = builds.load(Ordering::SeqCst);
    fixture.cleanup().await;
    // Then neither terminal-idle nor a fresh consumer has permission to rebuild.
    assert_eq!(
        replacements, 0,
        "preview opened over an unreleased program session"
    );
}
