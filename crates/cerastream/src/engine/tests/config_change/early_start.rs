use super::*;
use crate::engine::{composition::CompositionSession, SessionMode};
use serde_json::json;

async fn start_layout() -> (Engine, Arc<Counts>, StartParams) {
    gstreamer::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut start = start_params();
    start.pipeline = "v4l_mjpeg".into();
    start.input_id = Some("front".into());
    let layout: cerastream_ipc::messages::CompositionConfig = serde_json::from_value(json!({
        "secondary_input_id": "rear", "layout": "pip-top-right"
    }))
    .unwrap();
    start.composition = Some(layout.clone());
    let (build, counts) = planned_factory(vec![
        SessionPlan::healthy(),
        SessionPlan {
            connect_fails: true,
            ..SessionPlan::healthy()
        },
        SessionPlan::healthy(),
    ]);
    engine.set_test_session_factory(Arc::new(move || {
        let mut session = build()?;
        session.mode = SessionMode::Composition;
        session.switch = None;
        session.active = "front".into();
        session.composition = Some(CompositionSession::fake(
            gstreamer::ElementFactory::make("identity").build().unwrap(),
            session.active.clone(),
            layout.clone(),
            Default::default(),
        ));
        Ok(session)
    }));
    engine.start(start.clone()).await.unwrap();
    assert!(engine.known_good_confirmed().is_none());
    (engine, counts, start)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_layout_disable_before_first_tick_restores_the_layout() {
    let (engine, counts, start) = start_layout().await;
    assert_disable_reverts(engine, counts, start).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_layout_loss_before_suspension_does_not_retire_the_only_graph() {
    let (engine, counts, _) = start_layout().await;
    // The main camera stopped after one picture, before the suspension tick.
    engine.inner.lock().session.as_mut().unwrap().picture =
        crate::engine::launch_watch::Picture::fixture_with_frames(Arc::new(AtomicU64::new(1)));
    let disable = serde_json::from_value(json!({"composition": null})).unwrap();
    let error = engine.change_config(disable).await.unwrap_err();
    assert!(matches!(error, EngineError::ParamsInvalid(reason) if reason == REASON_NO_KNOWN_GOOD));
    assert_eq!(counts.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    assert!(engine.known_good_confirmed().is_none());
    engine.stop(None).await.unwrap();
}

async fn assert_disable_reverts(engine: Engine, counts: Arc<Counts>, expected: StartParams) {
    let disable = serde_json::from_value(json!({"composition": null})).unwrap();
    let result = engine.change_config(disable).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert!(result.reason.unwrap().contains("transport connect"));
    assert_eq!(counts.sessions.load(Ordering::SeqCst), 3);
    assert_eq!(engine.inner.lock().current_params.as_ref(), Some(&expected));
    engine.stop(None).await.unwrap();
}

async fn revert_after_layout_edit(confirmed: bool) {
    let (engine, counts, mut edited) = start_layout().await;
    if confirmed {
        engine.known_good_tick();
        assert_eq!(engine.known_good_confirmed().as_ref(), Some(&edited));
    }
    let layout = edited.composition.as_mut().unwrap();
    layout.layout = cerastream_ipc::messages::CompositionLayout::PbpLeftRight;
    layout.alpha = Some(0.4);
    let result = engine.run_live_composition_change(
        "side-by-side",
        edited.clone(),
        edited.clone(),
        edited.composition.clone().unwrap(),
    );
    assert_eq!(result.phase, ConfigChangePhase::Applied);
    assert_eq!(counts.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(engine.known_good_confirmed().is_some(), confirmed);
    assert_disable_reverts(engine, counts, edited).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_live_layout_before_first_tick() {
    revert_after_layout_edit(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_live_layout_after_first_tick() {
    revert_after_layout_edit(true).await;
}
