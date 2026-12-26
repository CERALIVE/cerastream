use super::*;
use crate::engine::{composition::CompositionSession, SessionMode};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_layout_disable_before_first_tick_restores_the_layout() {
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
        session.composition = Some(CompositionSession::new(
            gstreamer::ElementFactory::make("identity").build().unwrap(),
            session.active.clone(),
            layout.clone(),
        ));
        Ok(session)
    }));
    engine.start(start.clone()).await.unwrap();
    assert!(engine.known_good_confirmed().is_none());
    let disable = serde_json::from_value(json!({"composition": null})).unwrap();
    let result = engine.change_config(disable).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert!(result.reason.unwrap().contains("transport connect"));
    assert_eq!(counts.sessions.load(Ordering::SeqCst), 3);
    assert_eq!(engine.inner.lock().current_params.as_ref(), Some(&start));
    engine.stop(None).await.unwrap();
}
