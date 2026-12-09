use std::fs;

use super::*;

#[tokio::test]
async fn missing_last_end_retains_checkpoint_before_the_peer_timeout_panics() {
    gstreamer::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = Server::new(Arc::clone(&engine));
    let root = tempfile::tempdir().unwrap();
    let stream = json!(NEVER_SEEN);
    let mut peer = Peer::connect(&server).await;
    let mut checkpoint =
        camera_swap_checkpoint::Checkpoint::new(Arc::clone(&engine), stream.clone());
    checkpoint.root = root.path().to_path_buf();
    peer.checkpoint = Some(checkpoint);
    start_observing(&mut peer).await;
    peer.checkpoint.as_mut().unwrap().armed = true;

    // A live socket and its real authority snapshot, but no stream to publish an end.
    tokio::time::pause();
    let failure = tokio::spawn(async move {
        until_reaping(&engine, &mut peer, |frame| {
            frame["last_end"]["stream_id"] == stream
        })
        .await
    })
    .await
    .unwrap_err()
    .into_panic();
    assert!(failure
        .downcast_ref::<String>()
        .is_some_and(|text| text.starts_with("control response")));

    let dirs: Vec<_> = fs::read_dir(root.path()).unwrap().collect();
    assert_eq!(dirs.len(), 1);
    let path = dirs.into_iter().next().unwrap().unwrap().path();
    let report: Value =
        serde_json::from_slice(&fs::read(path.join("last-end.json")).unwrap()).unwrap();
    assert_eq!(report["deadline"], "control response");
    assert_eq!(report["engine"]["state"], "idle");
    assert_eq!(report["engine"]["retirement_pending"], false);
    assert_eq!(report["events_kept"], 1);
    assert_eq!(report["events"][0]["snapshot"], true);
    assert_eq!(report["events"][0]["state"], "idle");
    assert!(report["events"][0]["elapsed_us"].as_u64() < report["elapsed_us"].as_u64());
}
