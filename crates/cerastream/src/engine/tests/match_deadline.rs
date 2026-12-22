use super::*;
use cerastream_core::preview::{PreviewActivation, PreviewEvent};
use gst::StateChange::{PausedToReady, ReadyToPaused};
use tokio::sync::broadcast;

const SLOW_RELEASE: Duration = Duration::from_millis(1500);

/// A camera on a connected idle preview. Discovery loses its row while it is open.
fn previewed(fixture: &Fixture) -> (Arc<Engine>, StartParams, broadcast::Sender<PreviewEvent>) {
    let (engine, params) = camera(fixture, "width=320,height=240", "x264enc");
    let row = engine.device_registry_guard().get("rear").unwrap().clone();
    CAMERA.lock().as_mut().unwrap().returns_as = Some(row);
    let (publisher, _) = broadcast::channel(256);
    engine.set_preview_publisher(publisher.clone());
    let opened = engine.preview_leg_control().activate(Some("rear"));
    assert_eq!(opened, PreviewActivation::Active);
    (engine, params, publisher)
}

/// Start on the silent camera while its preview is slow to let go. Returns with the
/// preview about to open the camera again, held there until the sender fires.
async fn refuse(engine: &Arc<Engine>, params: StartParams) -> mpsc::Sender<()> {
    MUTE.store(true, Ordering::SeqCst);
    let (closing, close) = block(PausedToReady);
    let requested = Instant::now();
    let launch = Arc::clone(engine);
    let start = tokio::spawn(async move { launch.start(params).await });
    timeout(LIMIT, closing).await.unwrap().unwrap();
    let (reading, read) = block(ReadyToPaused);
    tokio::time::sleep_until((requested + SLOW_RELEASE).into()).await;
    assert_eq!(OPENS.load(Ordering::SeqCst), 1, "the preview still has it");
    close.send(()).unwrap();
    timeout(LIMIT, reading).await.unwrap().unwrap();

    MUTE.store(false, Ordering::SeqCst);
    let (reopening, reopen) = block(ReadyToPaused);
    read.send(()).unwrap();
    let reply = tokio::time::timeout_at((requested + LIMIT).into(), start).await;
    if reply.is_err() {
        reopen.send(()).unwrap();
    }
    let error = reply
        .expect("refused within five seconds of the request")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.rpc_data(),
        Some(json!({"reason":"no-picture-to-match"})),
        "{error:?}"
    );
    assert!(engine.inner.lock().vacant(), "the read closed its camera");
    timeout(LIMIT, reopening).await.unwrap().unwrap();
    reopen
}

async fn next_picture(publisher: &broadcast::Sender<PreviewEvent>) {
    let mut pictures = publisher.subscribe();
    timeout(LIMIT, async {
        while !matches!(pictures.recv().await.unwrap(), PreviewEvent::Au(_)) {}
    })
    .await
    .expect("the connected preview has a picture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_preview_never_delays_the_refusal_past_five_seconds() {
    if !in_own_process(
        "match_feed::deadline::a_connected_preview_never_delays_the_refusal_past_five_seconds",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, params, publisher) = previewed(&fixture);
    let reopen = refuse(&engine, params).await;
    reopen.send(()).unwrap();
    next_picture(&publisher).await;
    engine.preview_leg_control().deactivate();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_the_refusal_waits_for_the_returning_preview() {
    if !in_own_process(
        "match_feed::deadline::a_start_right_after_the_refusal_waits_for_the_returning_preview",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, params, publisher) = previewed(&fixture);
    let retry = StartParams {
        picture_shape: Some(PictureShape::Widescreen),
        ..params.clone()
    };
    let reopen = refuse(&engine, params).await;
    assert!(
        engine.lifecycle.try_lock().is_err(),
        "a Start could find the camera halfway open"
    );
    let launch = Arc::clone(&engine);
    let start = tokio::spawn(async move { launch.start(retry).await });
    reopen.send(()).unwrap();
    let result = timeout(LIMIT * 2, start).await.unwrap().unwrap().unwrap();
    assert_eq!(result.locked_size.as_deref(), Some("1920x1080"));
    assert_eq!(started(&engine).active_input.as_deref(), Some("rear"));
    next_picture(&publisher).await;
    engine.preview_leg_control().deactivate();
    engine.stop(None).await.unwrap();
}
