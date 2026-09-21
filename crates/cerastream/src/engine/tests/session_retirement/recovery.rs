use super::super::super::audio_backend::{AudioMonitorFactory, AudioMonitorHandle};
use super::*;
use cerastream_core::config::AudioBackend;
use cerastream_core::sources::DeviceRegistry;

struct Monitor;

impl AudioMonitorHandle for Monitor {
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }
    fn stop(&mut self) {}
}

impl AudioMonitorFactory for Monitor {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        _: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        Ok(Box::new(Self))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audio_backend_reload_waits_for_outstanding_session_release() {
    // Given a timed-out session still owning its original backend resources.
    let fixture = Fixture::new().await;
    fixture
        .engine
        .install_test_audio_monitor(Arc::new(Monitor))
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
        .unwrap();
    let active = fixture.engine.monitor_backend();
    fixture.cleanup().await;
    // Then persistence changes but the monitor is not replaced under the old owner.
    assert_eq!(
        result.applies,
        Some(cerastream_ipc::messages::ReloadApplies::NextSession)
    );
    assert_eq!(fixture.engine.cfg.lock().audio.backend, AudioBackend::Alsa);
    assert_eq!(active, Some(AudioBackend::Pipewire));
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
    stop.await.unwrap().unwrap();
    let retained = fixture.engine.inner.lock().retiring.is_some();
    fixture.cleanup().await;
    // Then stop's idempotent Idle result is not a release acknowledgement.
    assert_eq!(changed.reason.as_deref(), Some(REASON_TEARDOWN_TIMEOUT));
    assert!(matches!(started, Err(EngineError::AlreadyStreaming)));
    assert!(retained);
}
