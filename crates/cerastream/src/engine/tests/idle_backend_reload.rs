use super::*;
use crate::engine::audio_backend::{AudioMonitorFactory, AudioMonitorHandle};
use cerastream_core::sources::DeviceRegistry;
use parking_lot::Mutex;
use std::sync::mpsc;
use tokio::sync::oneshot;

const BOUND: Duration = Duration::from_secs(3);

struct MonitorGate {
    entered: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

struct Monitor {
    gate: Mutex<Option<MonitorGate>>,
    fail_first_switch: bool,
    fail_fallback: bool,
    pipewire_starts: AtomicUsize,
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
            let gate = self.gate.lock().take();
            if let Some(gate) = gate {
                gate.entered.send(()).unwrap();
                gate.release.recv_timeout(BOUND).unwrap();
                if self.fail_first_switch {
                    return Err("synthetic ALSA monitor start failed".into());
                }
            }
        } else if self.pipewire_starts.fetch_add(1, Ordering::Relaxed) > 0 && self.fail_fallback {
            return Err("synthetic PipeWire fallback failed".into());
        }
        Ok(Box::new(MonitorHandle))
    }
}

pub(super) fn hold_monitor(engine: &Engine) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    hold_monitor_with_failure(engine, false, false)
}

fn hold_monitor_with_failure(
    engine: &Engine,
    fail_first_switch: bool,
    fail_fallback: bool,
) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, waiting) = oneshot::channel();
    let (resume, release) = mpsc::channel();
    engine
        .install_test_audio_monitor(Arc::new(Monitor {
            gate: Mutex::new(Some(MonitorGate { entered, release })),
            fail_first_switch,
            fail_fallback,
            pipewire_starts: AtomicUsize::new(0),
        }))
        .unwrap();
    (waiting, resume)
}

#[tokio::test]
async fn idle_stop_on_another_connection_completes_while_monitor_start_is_held() {
    let (engine, _, server) = setup();
    let (waiting, resume) = hold_monitor(&engine);
    let mut reload = Peer::connect(&server).await;
    let mut operator = Peer::connect(&server).await;

    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(BOUND, waiting).await.unwrap().unwrap();
    let stop = timeout(
        Duration::from_millis(750),
        operator.call("stop", Value::Null),
    )
    .await;
    let start_before_apply = if stop.is_ok() {
        Some(
            timeout(BOUND, engine.start(race_start_params()))
                .await
                .unwrap(),
        )
    } else {
        None
    };
    resume.send(()).unwrap();
    assert_eq!(
        stop.expect("idle Stop on another connection must not wait for native monitor start")
            ["result"]["state"],
        "idle"
    );
    assert!(matches!(
        start_before_apply,
        Some(Err(EngineError::AlreadyStreaming))
    ));
    assert_eq!(reload.next().await["result"]["applies"], "next-session");
    assert_alsa_settled(&engine);
    timeout(BOUND, engine.start(race_start_params()))
        .await
        .unwrap()
        .unwrap();
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn timed_out_idle_reload_keeps_its_owner_until_late_apply_settles() {
    late_idle_apply(None).await;
}

#[tokio::test]
async fn next_session_save_supersedes_a_timed_out_idle_apply() {
    late_idle_apply(Some(AudioBackend::Pipewire)).await;
}

async fn late_idle_apply(superseding: Option<AudioBackend>) {
    let (engine, _, server) = setup();
    engine.change_deadlines.lock().teardown_ms = 300;
    let (waiting, resume) = hold_monitor(&engine);
    let mut reload = Peer::connect(&server).await;

    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(BOUND, waiting).await.unwrap().unwrap();
    let reply = timeout(Duration::from_secs(1), reload.next())
        .await
        .unwrap();
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.internal",
        "{reply}"
    );
    assert_eq!(
        reply["error"]["message"],
        "internal engine error: idle audio backend apply timed out; settlement is pending"
    );
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Pipewire);
    assert!(matches!(
        engine.start(race_start_params()).await,
        Err(EngineError::AlreadyStreaming)
    ));
    if superseding.is_some() {
        let mut newer = Peer::connect(&server).await;
        let result = timeout(
            Duration::from_millis(750),
            newer.call("reload-config", json!({"audio":{"backend":"pipewire"}})),
        )
        .await
        .expect("next-session save must not wait for held monitor start");
        assert_eq!(result["result"]["applies"], "next-session");
    }
    resume.send(()).unwrap();
    reap_idle_reload(&engine).await;
    assert_backend_settled(&engine, superseding.unwrap_or(AudioBackend::Alsa));
}

#[tokio::test]
async fn failed_idle_switch_reports_failure_but_lifts_the_fence_after_fallback() {
    assert_failed_idle_switch_recovers(false).await;
}

#[tokio::test]
async fn late_idle_switch_failure_with_fallback_lifts_the_fence_after_timeout() {
    assert_failed_idle_switch_recovers(true).await;
}

async fn assert_failed_idle_switch_recovers(late: bool) {
    let (engine, _, server) = setup();
    if late {
        engine.change_deadlines.lock().teardown_ms = 300;
    }
    let (waiting, resume) = hold_monitor_with_failure(&engine, true, false);
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(BOUND, waiting).await.unwrap().unwrap();
    if late {
        let pending = reload.next().await;
        assert_eq!(
            pending["error"]["message"],
            "internal engine error: idle audio backend apply timed out; settlement is pending"
        );
    }
    resume.send(()).unwrap();
    if late {
        reap_idle_reload(&engine).await;
    } else {
        assert_switch_failed(&reload.next().await);
    }
    assert_backend_settled(&engine, AudioBackend::Pipewire);
    timeout(BOUND, engine.start(race_start_params()))
        .await
        .unwrap()
        .unwrap();
    engine.stop(None).await.unwrap();
    let retry = reload
        .call("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    assert_eq!(retry["result"]["applied"]["audio"]["backend"], "alsa");
    assert_alsa_settled(&engine);
}

#[tokio::test]
async fn failed_idle_switch_without_fallback_fences_start_but_allows_retry() {
    let (engine, _, server) = setup();
    let (waiting, resume) = hold_monitor_with_failure(&engine, true, true);
    let mut reload = Peer::connect(&server).await;
    reload
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(BOUND, waiting).await.unwrap().unwrap();
    resume.send(()).unwrap();
    assert_switch_failed(&reload.next().await);
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Pipewire);
    assert_eq!(engine.monitor_backend(), None);
    assert_eq!(
        engine.audio_meter.lock().configured_backend(),
        AudioBackend::Pipewire
    );
    assert!(matches!(
        engine.start(race_start_params()).await,
        Err(EngineError::AlreadyStreaming)
    ));
    let retry = reload
        .call("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    assert_eq!(retry["result"]["applied"]["audio"]["backend"], "alsa");
    assert_alsa_settled(&engine);
}

#[tokio::test]
async fn superseded_idle_reload_does_not_acknowledge_a_preference_it_never_saved() {
    let (engine, _, server) = setup();
    let (waiting, resume) = hold_monitor(&engine);
    let mut older = Peer::connect(&server).await;
    let mut newer = Peer::connect(&server).await;
    older
        .send("reload-config", json!({"audio":{"backend":"alsa"}}))
        .await;
    timeout(BOUND, waiting).await.unwrap().unwrap();
    let winner = timeout(
        BOUND,
        newer.call("reload-config", json!({"audio":{"backend":"pipewire"}})),
    )
    .await
    .unwrap();
    assert_eq!(winner["result"]["applies"], "next-session");
    assert_eq!(winner["result"]["applied"]["audio"]["backend"], "pipewire");
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Pipewire);
    resume.send(()).unwrap();
    let (loser, ()) = tokio::join!(older.next(), reap_idle_reload(&engine));
    assert!(
        loser.get("result").is_none(),
        "superseded reload must not acknowledge applied values: {loser}"
    );
    assert_eq!(loser["error"]["data"]["code"], "cerastream.internal");
    assert_eq!(
        loser["error"]["data"]["reason"],
        "audio-backend-reload-superseded"
    );
    assert_eq!(
        loser["error"]["message"],
        "idle audio backend reload superseded by a newer save"
    );
    assert_backend_settled(&engine, AudioBackend::Pipewire);
}

fn assert_switch_failed(reply: &Value) {
    assert!(reply.get("result").is_none(), "{reply}");
    assert_eq!(reply["error"]["data"]["code"], "cerastream.internal");
    assert_eq!(
        reply["error"]["message"],
        "internal engine error: device monitor reconfigure: synthetic ALSA monitor start failed"
    );
}

async fn reap_idle_reload(engine: &Engine) {
    // Model the production supervisor after the reload no longer polls.
    timeout(BOUND, async {
        loop {
            engine.session_retirement_tick();
            if engine.inner.lock().retiring.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

fn assert_alsa_settled(engine: &Engine) {
    assert_backend_settled(engine, AudioBackend::Alsa);
}

fn assert_backend_settled(engine: &Engine, backend: AudioBackend) {
    assert!(engine.inner.lock().retiring.is_none());
    assert_eq!(engine.cfg.lock().audio.backend, backend);
    assert_eq!(engine.monitor_backend(), Some(backend));
    assert_eq!(engine.audio_meter.lock().configured_backend(), backend);
}
