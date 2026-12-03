use super::super::super::audio_backend::{AudioMonitorFactory, AudioMonitorHandle};
use super::super::super::config_change::TestChangeIo;
use super::*;
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::DeviceRegistry;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;
use tokio::sync::oneshot;

#[derive(Default)]
struct Monitor {
    refuse_alsa: bool,
    alsa_attempts: AtomicUsize,
}

struct MonitorHandle;

impl AudioMonitorHandle for MonitorHandle {
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }
    fn stop(&mut self) {}
}

impl AudioMonitorFactory for Monitor {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        if backend == AudioBackend::Alsa {
            self.alsa_attempts.fetch_add(1, Ordering::SeqCst);
            if self.refuse_alsa {
                return Err("synthetic ALSA monitor restart failure".into());
            }
        }
        Ok(Box::new(MonitorHandle))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audio_backend_reload_waits_for_outstanding_session_release() {
    // Given a timed-out session still owning its original backend resources.
    let fixture = Fixture::new().await;
    fixture
        .engine
        .install_test_audio_monitor(Arc::new(Monitor::default()))
        .unwrap();
    fixture.change().await;
    // When the operator persists a different next-session backend.
    let result = fixture
        .engine
        .reload_config_impl(
            serde_json::from_value(serde_json::json!({
                "audio": {"backend": "alsa"}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let active = fixture.engine.monitor_backend();
    let meter = fixture.engine.audio_meter.lock().configured_backend();
    fixture.cleanup().await;
    // Then persistence changes but the monitor is not replaced under the old owner.
    assert_eq!(
        result.applies,
        Some(cerastream_ipc::messages::ReloadApplies::NextSession)
    );
    assert_eq!(fixture.engine.cfg.lock().audio.backend, AudioBackend::Alsa);
    assert_eq!(active, Some(AudioBackend::Pipewire));
    assert_eq!(meter, AudioBackend::Pipewire);
    assert_eq!(fixture.engine.monitor_backend(), Some(AudioBackend::Alsa));
    assert_eq!(
        fixture.engine.audio_meter.lock().configured_backend(),
        AudioBackend::Alsa
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_monitor_restart_quarantines_terminal_retirement_after_native_release() {
    let fixture = Fixture::new().await;
    let monitor = Arc::new(Monitor {
        refuse_alsa: true,
        ..Monitor::default()
    });
    fixture
        .engine
        .install_test_audio_monitor(monitor.clone())
        .unwrap();
    fixture.change().await;
    let result = fixture
        .engine
        .reload_config_impl(
            serde_json::from_value(serde_json::json!({"audio": {"backend": "alsa"}})).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.applies,
        Some(cerastream_ipc::messages::ReloadApplies::NextSession)
    );
    assert_eq!(monitor.alsa_attempts.load(Ordering::SeqCst), 0);

    fixture.wedges.lock().releases.clear();
    tokio::time::timeout(BOUND, fixture.engine.await_session_retirement())
        .await
        .expect("the restore failure settled");
    assert_eq!(
        fixture.wedges.lock().observe(),
        (0, 0),
        "native release succeeded"
    );
    assert_eq!(monitor.alsa_attempts.load(Ordering::SeqCst), 1);
    assert!(fixture.engine.inner.lock().retiring.is_some());
    assert_eq!(
        fixture.engine.monitor_backend(),
        Some(AudioBackend::Pipewire)
    );
    assert_eq!(
        fixture.engine.audio_meter.lock().configured_backend(),
        AudioBackend::Pipewire
    );
    assert_eq!(fixture.engine.cfg.lock().audio.backend, AudioBackend::Alsa);
    assert!(matches!(
        fixture.engine.start(start_params()).await,
        Err(EngineError::AlreadyStreaming)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_reload_cannot_cross_clean_terminal_retirement_or_admit_start_before_commit() {
    let fixture = Fixture::new_at(usize::MAX).await;
    let engine = &fixture.engine;
    engine
        .install_test_audio_monitor(Arc::new(Monitor::default()))
        .unwrap();

    // Pause the real change after native release, before either failed graph
    // attempt can enter terminal retirement. No retirement slot exists yet.
    let (gap, at_gap) = oneshot::channel();
    let (finish_change, wait_to_fail) = mpsc::channel();
    let gate = Mutex::new(Some((gap, wait_to_fail)));
    *engine.test_change_io.lock() =
        Some(Arc::new(TestChangeIo::starting(Box::new(move |_, _| {
            let pause = gate.lock().take();
            if let Some((gap, wait_to_fail)) = pause {
                gap.send(()).unwrap();
                wait_to_fail.recv_timeout(BOUND).unwrap();
            }
            Err("synthetic graph failure".into())
        }))));
    let change = tokio::spawn({
        let engine = Arc::clone(engine);
        async move { engine.change_config(delta_720p()).await.unwrap() }
    });
    tokio::time::timeout(BOUND, at_gap).await.unwrap().unwrap();
    {
        let inner = engine.inner.lock();
        assert!(inner.session.is_none() && inner.retiring.is_none());
    }

    // Under the fault, the first poll applies ALSA here and pauses its save.
    // With lifecycle serialization, it instead waits behind the clean change.
    let (commit, wait_to_commit) = oneshot::channel();
    let (applied, at_commit) = oneshot::channel();
    let mut reload = pin!(engine.reload_config_with_commit_hooks(
        serde_json::from_value(serde_json::json!({"audio":{"backend":"alsa"}})).unwrap(),
        || {},
        async move {
            applied.send(()).unwrap();
            wait_to_commit.await.unwrap();
        },
    ));
    poll_fn(|cx| {
        assert!(reload.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    {
        let mut start = pin!(engine.start(start_params()));
        poll_fn(|cx| {
            assert!(
                start.as_mut().poll(cx).is_pending(),
                "change still owns Start admission"
            );
            Poll::Ready(())
        })
        .await;
    }
    finish_change.send(()).unwrap();
    let terminal = tokio::time::timeout(BOUND, change).await.unwrap().unwrap();
    assert_eq!(terminal.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(terminal.state, StreamState::Idle);
    assert!(terminal.reason.unwrap().contains("rollback:"));
    assert!(engine.inner.lock().retiring.is_none());

    poll_fn(|cx| {
        assert!(reload.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    tokio::time::timeout(BOUND, at_commit)
        .await
        .unwrap()
        .expect("idle apply reached its save boundary");
    let start_before_commit = tokio::time::timeout(BOUND, engine.start(start_params()))
        .await
        .unwrap();
    commit.send(()).unwrap();
    let applied = tokio::time::timeout(BOUND, reload).await.unwrap().unwrap();
    assert_eq!(
        applied.applies,
        Some(cerastream_ipc::messages::ReloadApplies::NextSession)
    );
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Alsa);
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
    assert_eq!(
        engine.audio_meter.lock().configured_backend(),
        AudioBackend::Alsa
    );
    assert!(
        matches!(start_before_commit, Err(EngineError::AlreadyStreaming)),
        "Start cannot cross idle apply and save"
    );
    tokio::time::timeout(BOUND, engine.start(start_params()))
        .await
        .unwrap()
        .unwrap();
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timeout_retains_pollable_owner_until_late_release() {
    // Given a timed-out native stop, independently of any attempted replacement.
    let fixture = Fixture::new().await;
    fixture.change().await;
    let retained = fixture.engine.inner.lock().retiring.is_some();
    let healthy = fixture.engine.watchdog_healthy();
    let capture_active = fixture.engine.capture_active();
    // When supervision polls the permanent-until-released wedge repeatedly.
    let started = Instant::now();
    for _ in 0..300 {
        fixture.engine.session_retirement_tick();
    }
    let elapsed = started.elapsed();
    let cost = fixture.wedges.lock().observe();
    fixture.cleanup().await;
    // Then ownership remains visible, with no native wait on the tick thread.
    assert!(
        retained,
        "the teardown owner was abandoned after the deadline"
    );
    assert!(
        !healthy,
        "pending native teardown must not pet the watchdog"
    );
    assert!(capture_active, "EDID mutation must remain capture-fenced");
    assert_eq!(cost, (1, 2));
    assert!(
        elapsed < Duration::from_millis(500),
        "blocking retirement poll: {elapsed:?}"
    );
    assert!(fixture.engine.watchdog_healthy());
    fixture
        .engine
        .start(start_params())
        .await
        .expect("late release permits a new start");
    fixture.wedges.lock().entered();
    fixture.wedges.lock().releases.clear();
    fixture.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_replacement_teardown_is_fenced() {
    assert_later_retirement_fenced(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_rollback_teardown_is_fenced() {
    assert_later_retirement_fenced(2).await;
}

async fn assert_later_retirement_fenced(wedge_at: usize) {
    // Given a healthy original followed by a frozen replacement/rollback graph.
    let fixture = Fixture::new_at(wedge_at).await;
    // When that later transaction phase exceeds the teardown deadline.
    fixture.change().await;
    fixture.wedges.lock().entered();
    let second = fixture.engine.start(start_params()).await;
    let retained = fixture.engine.inner.lock().retiring.is_some();
    fixture.cleanup().await;
    // Then every timeout site uses the same process-lifetime fence.
    assert!(retained);
    assert!(matches!(second, Err(EngineError::AlreadyStreaming)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_change_keeps_retirement_and_preview_fenced() {
    // Given a real change task waiting on native release.
    let fixture = Fixture::new().await;
    let engine = Arc::clone(&fixture.engine);
    let change = tokio::spawn(async move { engine.change_config(delta_720p()).await });
    tokio::time::timeout(BOUND, async {
        while fixture.engine.inner.lock().retiring.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // When its caller disappears before the timeout has even elapsed.
    change.abort();
    assert!(change.await.unwrap_err().is_cancelled());
    fixture.engine.session_retirement_tick();
    let next = fixture.engine.start(start_params()).await;
    let preview = fixture
        .engine
        .preview_leg_control()
        .activate(Some("camera"));
    fixture.cleanup().await;
    // Then cancellation cannot transfer release authority to a fresh request.
    assert!(matches!(next, Err(EngineError::AlreadyStreaming)));
    assert_eq!(
        preview,
        super::super::super::PreviewActivation::Failed(
            super::super::super::PreviewSourceFailure::DeviceBusy
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_start_stop_and_preview_cannot_clear_pending_retirement() {
    // Given a change blocked behind the real native task join.
    let fixture = Fixture::new().await;
    let change_engine = Arc::clone(&fixture.engine);
    let change = tokio::spawn(async move { change_engine.change_config(delta_720p()).await });
    tokio::time::timeout(BOUND, async {
        while fixture.engine.inner.lock().retiring.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // When a start and stop queue behind that change while preview demand races.
    let start_engine = Arc::clone(&fixture.engine);
    let start = tokio::spawn(async move { start_engine.start(start_params()).await });
    let stop_engine = Arc::clone(&fixture.engine);
    let stop = tokio::spawn(async move { stop_engine.stop(None).await });
    fixture
        .engine
        .preview_leg_control()
        .activate(Some("camera"));
    let changed = change.await.unwrap().unwrap();
    let started = start.await.unwrap();
    assert!(matches!(
        stop.await.unwrap(),
        Err(EngineError::StopRetiring(_))
    ));
    let retained = fixture.engine.inner.lock().retiring.is_some();
    fixture.cleanup().await;
    // Stop reports the retained owner rather than acknowledging release.
    assert_eq!(changed.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    assert!(matches!(started, Err(EngineError::AlreadyStreaming)));
    assert!(retained);
}
