use super::*;
use cerastream_ipc::messages::ReloadConfigParams;

async fn adapted_backup() -> (Matrix, DiscoveredDevice, DiscoveredDevice) {
    let mut matrix = slower_backup();
    let (primary, backup) = {
        let registry = matrix.engine.device_registry_guard();
        (
            registry.get("a-cam").unwrap().clone(),
            registry.get("b-cam").unwrap().clone(),
        )
    };
    failover_policy(&matrix, FailoverRatePolicy::Adapt);
    matrix.registry(vec![backup.clone()]);
    let since = matrix
        .engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .automatic_failover
        .as_ref()
        .unwrap()
        .since;
    matrix
        .engine
        .rate_adapt_tick_at(since + Duration::from_secs(5));
    let projection = matrix
        .engine
        .inner
        .lock()
        .intent
        .pending
        .as_ref()
        .expect("Adapt queued")
        .projection
        .clone();
    matrix.internal_factory(Arc::new(Mutex::new(vec![Ok(projection)])));
    assert!(matrix
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    matrix.await_transition().await;
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    (matrix, primary, backup)
}

fn queue_restore(matrix: &Matrix) -> Instant {
    let committed = matrix
        .engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .rebind
        .as_ref()
        .unwrap()
        .committed_at["a-cam"];
    let stable = committed + Duration::from_secs(3);
    matrix.engine.rate_adapt_tick_at(stable);
    assert_eq!(
        matrix
            .engine
            .inner
            .lock()
            .intent
            .pending
            .as_ref()
            .unwrap()
            .kind,
        TransitionKind::Restore
    );
    stable
}

async fn take_restore(engine: &Engine) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine.inner.lock().change_in_flight {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Restore claimed the request and is waiting for lifecycle");
}

async fn drop_stale_restore(keep_output: bool) -> (Matrix, DiscoveredDevice, DiscoveredDevice) {
    let (mut matrix, primary, backup) = adapted_backup().await;
    let outgoing = matrix.last_session_id.clone();
    matrix.registry(vec![primary.clone(), backup.clone()]);
    let stable = queue_restore(&matrix);
    let engine = Arc::clone(&matrix.engine);
    let lifecycle = engine.lifecycle.lock().await;
    let intended = engine.inner.lock().intent.intended.clone().unwrap();
    let builds = Arc::new(Mutex::new(vec![
        Err(EngineError::Internal("intended camera is gone".into())),
        Ok(standby_only_projection(&intended)),
    ]));
    matrix.internal_factory(Arc::clone(&builds));

    let handle = tokio::runtime::Handle::current();
    assert!(engine.internal_transition_tick(&handle));
    take_restore(&engine).await;
    if keep_output {
        let reply = engine
            .reload_config(ReloadConfigParams {
                failover_rate_policy: Some(FailoverRatePolicy::Retime),
                ..Default::default()
            })
            .await
            .expect("Keep Output acknowledged");
        assert_eq!(
            reply.applied.failover_rate_policy,
            Some(FailoverRatePolicy::Retime)
        );
    }
    // A committed registry removal can precede the next rebind tick.
    *engine.device_registry_guard() = registry(vec![backup.clone()]);
    drop(lifecycle);
    matrix.await_transition().await;

    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().session_id,
        outgoing,
        "a stale Restore retired the graph carrying the backup"
    );
    assert_eq!(builds.lock().unwrap().len(), 2, "no replacement built");
    engine.rate_adapt_tick_at(stable);
    assert!(
        engine.inner.lock().intent.pending.is_none(),
        "absent camera requeued"
    );
    engine.capture_rebind_tick();
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    (matrix, primary, backup)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_stale_restore_keeps_backup_under_keep_output() {
    let (matrix, _, _) = drop_stale_restore(true).await;
    matrix.engine.stop(None).await.expect("cleanup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_stale_restore_can_restore_after_camera_rejoins() {
    let (mut matrix, primary, backup) = drop_stale_restore(false).await;
    matrix.registry(vec![primary, backup]);
    queue_restore(&matrix);
    let intended = matrix.engine.inner.lock().intent.intended.clone().unwrap();
    matrix.internal_factory(Arc::new(Mutex::new(vec![Ok(intended)])));
    assert!(matrix
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    matrix.await_transition().await;
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    {
        let inner = matrix.engine.inner.lock();
        assert_eq!(inner.current_params.as_ref().unwrap().framerate, Some(30.0));
        assert!(inner.intent.suspension.is_none());
    }
    matrix.engine.stop(None).await.expect("cleanup");
}

fn plan_successful_restore(matrix: &Matrix) {
    let intended = matrix.engine.inner.lock().intent.intended.clone().unwrap();
    matrix.internal_factory(Arc::new(Mutex::new(vec![Ok(intended)])));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_restore_review_discovery_contention_does_not_delay_admission() {
    let (mut matrix, primary, backup) = adapted_backup().await;
    matrix.registry(vec![primary, backup]);
    queue_restore(&matrix);
    plan_successful_restore(&matrix);

    // Hold discovery through the admission edge, not through the existing
    // rebuild that is already allowed to read it.
    let engine = Arc::clone(&matrix.engine);
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let discovery = std::thread::spawn(move || {
        let _guard = engine.device_registry_guard();
        locked.send(()).unwrap();
        held.recv().unwrap();
    });
    ready.await.expect("discovery locked");
    assert!(matrix
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    let admitted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = matrix.rx.recv().await.expect("live status receiver");
            if matches!(&event.params, Event::Status { active_encode: Some(encode), .. }
                if encode.capture.as_ref().and_then(|capture| capture.transition.as_ref())
                    .is_some_and(|transition| transition.kind == TransitionKind::Restore))
            {
                break;
            }
        }
    })
    .await;
    release.send(()).unwrap();
    discovery.join().unwrap();
    matrix.await_transition().await;
    matrix.engine.stop(None).await.expect("cleanup");
    admitted.expect("Restore must admit teardown without waiting for discovery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_restore_review_manual_switch_supersedes_taken_restore() {
    let (mut matrix, primary, backup) = adapted_backup().await;
    matrix.registry(vec![primary.clone(), backup.clone()]);
    matrix.registry(vec![primary.clone()]);
    matrix.registry(vec![primary, backup]);
    queue_restore(&matrix);
    plan_successful_restore(&matrix);
    let outgoing = matrix.last_session_id.clone();

    let engine = Arc::clone(&matrix.engine);
    let lifecycle = engine.lifecycle.lock().await;
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    take_restore(&engine).await;
    engine
        .switch_input(SwitchInputParams {
            input_id: "b-cam".into(),
            mode: InputMode::Manual,
        })
        .await
        .expect("operator selects the other returned camera");
    drop(lifecycle);
    matrix.await_transition().await;

    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().session_id,
        outgoing,
        "the taken Restore retired the user's chosen graph"
    );
    matrix.checkpoint(CaptureState::Normal, "b-cam", &[]);
    engine.stop(None).await.expect("cleanup");
}

async fn refresh_primary_serial(serial: Option<&str>) -> (Matrix, String) {
    let (matrix, mut primary, backup) = adapted_backup().await;
    primary.serial = Some("intended-camera-serial".into());
    matrix.registry(vec![primary.clone(), backup]);
    queue_restore(&matrix);
    plan_successful_restore(&matrix);
    let outgoing = matrix.last_session_id.clone();

    primary.serial = serial.map(str::to_owned);
    {
        let mut discovery = matrix.engine.device_registry_guard();
        let now = Instant::now();
        discovery.observe_added(primary, now);
        discovery.flush(now);
    }
    assert!(matrix
        .engine
        .internal_transition_tick(&tokio::runtime::Handle::current()));
    matrix.await_transition().await;
    (matrix, outgoing)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_restore_review_missing_serial_does_not_veto_restore() {
    let (mut matrix, outgoing) = refresh_primary_serial(None).await;
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    assert_ne!(matrix.last_session_id, outgoing, "Restore must rebuild");
    matrix.engine.stop(None).await.expect("cleanup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_stale_restore_rejects_same_node_with_different_serial() {
    let (mut matrix, outgoing) = refresh_primary_serial(Some("replacement-camera-serial")).await;
    matrix.checkpoint(CaptureState::Normal, "b-cam", &[]);
    assert_eq!(matrix.last_session_id, outgoing, "Restore must not rebuild");
    matrix.engine.stop(None).await.expect("cleanup");
}
