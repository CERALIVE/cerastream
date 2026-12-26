use super::*;
use crate::engine::srt_ingest_standby_tests::{alone, match_network, params};

async fn failed_change(pipeline: &str) {
    gst::init().unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    let transport = Arc::new(RejectOnce::default());
    fixture.set_transport(&mut engine, transport.clone());
    let mut start = params(pipeline);
    start.resolution = Some("1280x720".into());
    start.framerate = Some(30.0);
    start.audio = Some(serde_json::from_value(json!({"mode":"none"})).unwrap());
    engine.start(start).await.unwrap();
    // Observe real program video without running the tick that saves it.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            {
                let inner = engine.inner.lock();
                let s = inner.session.as_ref().unwrap();
                if s.gate_sample().satisfied() && s.picture.proved(&s.picture.graph.state.lock()) {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let before = engine.inner.lock().current_params.clone().unwrap();
    assert!(engine.known_good_confirmed().is_none());
    transport.0.store(true, Ordering::SeqCst);
    let delta = serde_json::from_value(json!({"framerate":25})).unwrap();
    let result = engine.change_config(delta).await.unwrap();
    assert!(!transport.0.load(Ordering::SeqCst));
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    assert_eq!(engine.inner.lock().current_params.as_ref(), Some(&before));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_picture_before_first_tick_survives_failed_change() {
    failed_change("generic_test_pattern").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srt_before_first_tick_survives_failed_change() {
    let (_, module) = module_path!().split_once("::").unwrap();
    if alone(&format!(
        "{module}::srt_before_first_tick_survives_failed_change"
    )) {
        return;
    }
    let (_lease, port) = match_network::listener();
    let _publisher = match_network::white(port, 320, 240);
    failed_change("srt").await;
}
