use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    Send,
    Drop,
    Panic,
}

struct HeldTransport {
    hold: Hold,
    socket: UdpSocket,
    ready: mpsc::Sender<()>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl HeldTransport {
    fn wait(&self) {
        let gate = self.gate.lock().take();
        if let Some(gate) = gate {
            self.ready.send(()).unwrap();
            let _ = gate.recv();
        }
    }
}

impl Transport for HeldTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
        if self.hold == Hold::Send {
            self.wait();
        }
        Ok(bytes.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {
        assert!(self.hold != Hold::Panic, "injected native teardown panic");
    }
}

impl Drop for HeldTransport {
    fn drop(&mut self) {
        if self.hold == Hold::Drop {
            self.wait();
        }
    }
}

struct Held {
    engine: Arc<Engine>,
    release: Option<mpsc::Sender<()>>,
    ready: mpsc::Receiver<()>,
    socket: PathBuf,
}

impl Held {
    async fn new(hold: Hold) -> Self {
        gst::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        engine.set_change_deadlines(fast_deadlines());
        let (release, gate) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let transport = HeldTransport {
            hold,
            socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
            ready: entered,
            gate: Mutex::new(Some(gate)),
        };
        let socket =
            std::fs::read_link(format!("/proc/self/fd/{}", transport.socket.as_raw_fd())).unwrap();
        let transport = Mutex::new(Some(transport));
        engine.set_test_session_factory(Arc::new(move || {
            let transport = transport.lock().take().expect("one session");
            Ok(Session::fake_passthrough(Arc::new(transport)))
        }));
        engine.start(start_params()).await.unwrap();
        Self {
            engine,
            release: Some(release),
            ready,
            socket,
        }
    }

    fn socket_open(&self) -> bool {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|target| target == self.socket)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn field_destruction_must_finish_before_release_acknowledgement() {
    // Given native teardown that returns, followed by a blocked resource destructor.
    let mut held = Held::new(Hold::Drop).await;
    let engine = Arc::clone(&held.engine);
    let change = tokio::spawn(async move { engine.change_config(delta_720p()).await });
    held.ready
        .recv_timeout(BOUND)
        .expect("field destructor entered");
    // When the outer deadline expires during Drop rather than pipeline NULL.
    let result = change.await.unwrap().unwrap();
    let retained = held.engine.inner.lock().retiring.is_some();
    let socket_open = held.socket_open();
    held.release.take();
    reap(&held.engine).await;
    // Then release was not acknowledged early and the actual fd eventually closes.
    assert_eq!(result.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    assert!(retained && socket_open);
    assert!(!held.socket_open());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_bypasses_exit_hooks_with_an_unreleased_transport() {
    const CHILD: &str = "CERASTREAM_TEST_UNRELEASED_EXIT";
    if std::env::var_os(CHILD).is_some() {
        let held = Held::new(Hold::Send).await;
        held.engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .egress
            .ring
            .push(&[0x47; 188], 0);
        held.ready
            .recv_timeout(Duration::from_secs(3))
            .expect("send entered");
        *held.engine.runner.seams.retirement_limit.lock() = Some(Duration::from_millis(300));
        held.engine.shutdown().await;
        assert!(held.socket_open());
        assert!(held.engine.inner.lock().retiring.as_ref().unwrap().failed());
        extern "C" fn cleanup() {
            signal_hook::low_level::exit(42);
        }
        // SAFETY: child-only, static callback with no borrowed state.
        assert_eq!(unsafe { libc::atexit(cleanup) }, 0);
        let _ = crate::run::finish_shutdown(&held.engine, &crate::notify::SystemdNotifier);
        return;
    }
    let status = std::process::Command::new("timeout")
        .args(["--signal=KILL", "10s"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::shutdown_bypasses_exit_hooks_with_an_unreleased_transport"
            )
            .split_once("::")
            .unwrap()
            .1,
        ])
        .env(CHILD, "1")
        .env_remove("NOTIFY_SOCKET")
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(1),
        "normal exit ran the cleanup hook: {status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_config_teardown_retains_stalled_egress_owner() {
    // Given an egress send holding a real socket beyond the ordinary join budget.
    let mut held = Held::new(Hold::Send).await;
    held.engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .egress
        .ring
        .push(&[0x47; 188], 0);
    held.ready.recv_timeout(BOUND).expect("egress send entered");
    // When change-config runs its retained unwind against that blocked worker.
    let result = held.engine.change_config(delta_720p()).await.unwrap();
    let retained = held.engine.inner.lock().retiring.is_some();
    let socket_open = held.socket_open();
    held.release.take();
    reap(&held.engine).await;
    // Then no completed-session receipt can hide an abandoned egress owner.
    assert_eq!(result.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    assert!(retained && socket_open);
    assert!(!held.socket_open());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_panic_is_not_successful_release() {
    // Given an unwinding teardown worker, not a normal completion acknowledgement.
    let held = Held::new(Hold::Panic).await;
    // When the failed worker is polled by both the waiter and supervision.
    let result = held.engine.change_config(delta_720p()).await.unwrap();
    held.engine.session_retirement_tick();
    // Then the completed join cannot release admission or pet the watchdog.
    assert_eq!(result.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    assert!(held.engine.inner.lock().retiring.is_some());
    assert!(!held.engine.watchdog_healthy());
    assert!(matches!(
        held.engine.start(start_params()).await,
        Err(EngineError::AlreadyStreaming)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supervision_does_not_block_on_preview_rearm() {
    // Given late session release followed by a deliberately stalled idle builder.
    let fixture = Fixture::new().await;
    let (release, gate) = mpsc::channel::<()>();
    let (entered, ready) = mpsc::channel();
    let gate = Mutex::new(Some(gate));
    fixture
        .engine
        .preview_leg
        .set_idle_builder(Box::new(move |_| {
            let wait = gate.lock().take();
            if let Some(wait) = wait {
                entered.send(()).unwrap();
                let _ = wait.recv();
            }
            super::super::super::IdleBuildOutcome::Failed(
                super::super::super::PreviewSourceFailure::DeviceBusy,
            )
        }));
    fixture
        .engine
        .preview_leg_control()
        .activate(Some("camera"));
    fixture.change().await;
    fixture.wedges.lock().releases.clear();
    ready
        .recv_timeout(BOUND)
        .expect("late preview rearm entered");
    // When supervision encounters that incomplete finalization job.
    let started = Instant::now();
    fixture.engine.session_retirement_tick();
    let elapsed = started.elapsed();
    let pending = fixture.engine.inner.lock().retiring.is_some();
    drop(release);
    fixture.cleanup().await;
    // Then the tick did no native work, and retained ownership until finalization.
    assert!(pending);
    assert!(elapsed < Duration::from_millis(100));
}
