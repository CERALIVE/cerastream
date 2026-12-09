use super::*;

#[tokio::test]
async fn missing_last_end_retains_checkpoint_after_the_peer_timeout_panics() {
    static MAILBOX: Mailbox = Mailbox::new();
    gstreamer::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = Server::new(Arc::clone(&engine));
    let root = tempfile::tempdir().unwrap();
    let stream = json!(NEVER_SEEN);
    let mut peer = Peer::connect(&server).await;
    peer.checkpoint = Some(Checkpoint::new(stream.clone()));
    start_observing(&mut peer).await;
    let (complete, mut written) = tokio::sync::mpsc::unbounded_channel();
    let checkpoint = peer.checkpoint.as_mut().unwrap();
    checkpoint.prepare_at(
        &MAILBOX,
        Arc::clone(&engine),
        root.path().to_path_buf(),
        move |stage| {
            if matches!(stage, ReportStage::Finished) {
                complete.send(()).unwrap();
            }
        },
    );
    checkpoint.arm();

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

    tokio::time::resume();
    timeout(Duration::from_secs(2), written.recv())
        .await
        .unwrap()
        .unwrap();
    let path = report_path(root.path());
    let report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(!path.with_file_name("last-end.partial").exists());
    assert_eq!(report["deadline"], "control response");
    assert_eq!(report["engine"]["state"], "idle");
    assert_eq!(report["engine"]["retirement_pending"], false);
    assert_eq!(report["events_kept"], 1);
    assert_eq!(report["events"][0]["snapshot"], true);
    assert_eq!(report["events"][0]["state"], "idle");
    assert!(report["events"][0]["elapsed_us"].as_u64() < report["elapsed_us"].as_u64());
}
