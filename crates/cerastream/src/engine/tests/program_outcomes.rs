use super::*;
use cerastream_ipc::messages::ConfigChangePhase;

pub(super) fn pause(
    engine: &Engine,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (at, entered) = tokio::sync::oneshot::channel();
    let (next, held) = tokio::sync::oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((at, held));
    (entered, next)
}

impl Recorder {
    fn withhold(&self) -> std::sync::mpsc::Sender<()> {
        let (send, recv) = std::sync::mpsc::channel();
        *self.hold.lock() = Some(recv);
        send
    }
}

pub(super) async fn edit(engine: &Engine) -> cerastream_ipc::messages::ChangeConfigResult {
    engine
        .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_mux_error_before_fresh_commit_revokes_playing() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    let (at, proceed) = pause(&engine);
    let worker = engine.clone();
    let start = tokio::spawn(async move { worker.start(params("none")).await });
    timeout(Duration::from_secs(3), at).await.unwrap().unwrap();
    let mux = record
        .last()
        .pipeline
        .upgrade()
        .unwrap()
        .by_name("mux")
        .unwrap();
    gst::element_error!(mux, gst::StreamError::Mux, ("program error"));
    proceed.send(()).unwrap();
    assert!(start.await.unwrap().is_err());
    assert!(engine.inner.lock().session.is_none());
    assert!(engine.known_good_confirmed().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_in_the_selector_is_not_granted_by_a_new_choice() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], true);
    let (publisher, _viewer) = tokio::sync::broadcast::channel(128);
    engine.set_preview_publisher(publisher);
    engine.start(params("none")).await.unwrap();
    let film = record.last();
    let (release, wait) = std::sync::mpsc::channel();
    *film.release.lock() = Some(wait);
    timeout(Duration::from_secs(3), film.held.notified())
        .await
        .unwrap();
    let cut = film.program.lock().len();
    assert!(cut > 0);
    engine
        .switch_input(SwitchInputParams {
            input_id: "front".into(),
            mode: InputMode::Manual,
        })
        .await
        .unwrap();
    release.send(()).unwrap();
    record.until(|| film.tee.lock().len() > cut + 2).await;
    record.confirm(&engine).await;
    let witnessed = engine.known_good_confirmed().unwrap();
    engine.stop(None).await.unwrap();
    assert!(film.program.lock()[cut..].iter().all(|&y| y == 81));
    assert!(film.tee.lock()[cut..].iter().all(|&y| y == 81));
    assert_eq!(witnessed.input_id.as_deref(), Some("front"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn camera_apply_keeps_proof_that_arrives_after_the_promotion_check() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    *record.scene.lock() = Scene::One;
    engine.start(params("none")).await.unwrap();
    // One image spans enough transport groups, but cannot prove the camera.
    record
        .until(|| {
            let inner = engine.inner.lock();
            inner.session.as_ref().unwrap().gate_sample().satisfied()
        })
        .await;
    let before = current(&engine);
    let (entered, at_check) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    *engine.rollback_proof_barrier.lock() = Some((entered, wait));
    record.reject.store(true, Ordering::SeqCst);
    let worker = engine.clone();
    let change = tokio::spawn(async move { edit(&worker).await });
    timeout(Duration::from_secs(4), at_check)
        .await
        .unwrap()
        .unwrap();
    assert!(engine.known_good_confirmed().is_none());
    assert_eq!(record.last().program.lock().len(), 1);
    *record.scene.lock() = Scene::Open;
    record
        .until(|| {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let state = session.picture.graph.state.lock();
            session.picture.proved(&state)
        })
        .await;
    resume.send(()).unwrap();
    let reply = change.await.unwrap();
    assert!(!record.reject.load(Ordering::SeqCst));
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(reply.state, StreamState::Streaming);
    assert_eq!(current(&engine), before);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_eos_can_use_a_fresh_peer_but_not_the_failed_proof() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], false);
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let (at, proceed) = pause(&engine);
    record.reject.store(true, Ordering::SeqCst);
    let worker = engine.clone();
    let change = tokio::spawn(async move { edit(&worker).await });
    timeout(Duration::from_secs(4), at).await.unwrap().unwrap();
    let film = record.last();
    assert_eq!(record.films.lock().len(), 3);
    let camera = film.source.lock().as_ref().unwrap().upgrade().unwrap();
    let send = record.withhold();
    assert!(camera
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    proceed.send(()).unwrap();
    timeout(Duration::from_secs(2), record.waiting.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            record.group.notified().await;
            if film.program.lock().iter().filter(|&&y| y == 81).count() >= 4 {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(!change.is_finished());
    send.send(()).unwrap();
    let reply = change.await.unwrap();
    let active = current(&engine).0;
    let proven = engine.known_good_confirmed().unwrap();
    let sent = film.bytes.lock().len();
    record.until(|| film.bytes.lock().len() > sent).await;
    engine.stop(None).await.unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(active, "front");
    assert_eq!(proven.input_id.as_deref(), Some("front"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playing_without_a_send_keeps_the_trial_but_never_applies_it() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], false);
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let before = engine.known_good_confirmed().unwrap();
    let (at, proceed) = pause(&engine);
    let worker = engine.clone();
    let change = tokio::spawn(async move { edit(&worker).await });
    timeout(Duration::from_secs(3), at).await.unwrap().unwrap();
    let send = record.withhold();
    let film = record.last();
    proceed.send(()).unwrap();
    timeout(Duration::from_secs(2), record.waiting.notified())
        .await
        .unwrap();
    let reply = timeout(Duration::from_secs(6), change)
        .await
        .unwrap()
        .unwrap();
    assert!(film.bytes.lock().is_empty());
    send.send(()).unwrap();
    record.until(|| !film.bytes.lock().is_empty()).await;
    engine.known_good_tick();
    let active = current(&engine);
    let confirmed = engine.known_good_confirmed().unwrap();
    engine.stop(None).await.unwrap();
    assert_eq!(active.0, "rear");
    assert_eq!(active.1.framerate, Some(25.));
    assert_eq!(active.2.framerate, before.framerate);
    assert_eq!(confirmed, before);
    assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert_eq!(reply.state, StreamState::Streaming);
    assert_eq!(record.films.lock().len(), 2);
    assert!(film.program.lock().iter().all(|&y| y == 235));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_preferred_spare_cannot_hide_the_third_picture() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear", "third"], false);
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    *record.scene.lock() = Scene::Cold;
    let result = timeout(Duration::from_secs(9), edit(&engine))
        .await
        .unwrap();
    let choice = current(&engine).0;
    let film = record.last();
    let sent = film.bytes.lock().len();
    record.until(|| film.bytes.lock().len() > sent).await;
    let degraded = engine.inner.lock().session.as_ref().unwrap().cameras.lost();
    engine.stop(None).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(choice, "third");
    assert!(degraded.contains(&"rear".to_owned()) && degraded.contains(&"front".to_owned()));
    assert!(film.program.lock().iter().all(|&y| y == 41));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_silent_pick_never_leaks_a_healthy_peer() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], false);
    *record.scene.lock() = Scene::NoRear;
    let start = timeout(Duration::from_secs(7), engine.start(params("none")))
        .await
        .unwrap();
    assert!(start.is_err());
    assert!(record.last().front.load(Ordering::SeqCst));
    assert!(record.last().program.lock().is_empty());
    assert!(record.last().bytes.lock().is_empty());
    assert!(engine.inner.lock().session.is_none());
}
