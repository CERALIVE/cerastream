use super::*;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::TargetedStopOutcome;
use tokio::sync::oneshot;
use tokio::time::timeout;

#[path = "listing_handoff.rs"]
mod handoff;

fn pending_pick(fixture: &Fixture) -> (Arc<Engine>, DiscoveredDevice, oneshot::Receiver<usize>) {
    let a = bench(fixture.root());
    let twin = discovered(C, "6-1", &plug("6-1", "6", "9", SERIAL, true));
    let engine = Arc::new(engine_with(fixture, vec![twin]));
    let (sent, payload) = oneshot::channel();
    BUS.lock().as_mut().unwrap().first_payload = Some(sent);
    (engine, a, payload)
}

fn observe(
    engine: &Engine,
) -> oneshot::Receiver<Option<cerastream_ipc::start_attempt::StartAttemptId>> {
    let (send, receive) = oneshot::channel();
    *engine.listing_wait.lock() = Some(send);
    receive
}

fn list(engine: &Engine, camera: DiscoveredDevice) {
    let mut registry = engine.device_registry_guard();
    let now = Instant::now();
    registry.observe_video(camera, now);
    registry.flush(now);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_listing_streams_the_pick_not_the_playable_twin() {
    if !in_own_process(
        module_path!(),
        "late_listing_streams_the_pick_not_the_playable_twin",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let mut start = tokio::spawn(prepared_start(engine.clone(), picked_params()));
    tokio::select! {
        reply = &mut start => panic!("Start finished before discovery: {}", reply.unwrap()),
        id = waiting => assert!(id.unwrap().is_some()),
    }
    assert!(opened_ports().is_empty());
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    list(&engine, a);
    let reply = start.await.unwrap();
    assert_eq!(reply["result"]["state"], "streaming", "{reply}");
    assert!(
        timeout(Duration::from_secs(3), payload)
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let switch = session.switch.as_ref().unwrap();
        assert_eq!(
            switch.property::<gst::Pad>("active-pad"),
            *session.leg_pad(A).unwrap()
        );
    }
    engine.stop(None).await.unwrap();
    assert_eq!(
        opened_ports().iter().filter(|p| **p == Some("5-1")).count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_pick_keeps_its_error_and_only_waits_for_a_present_node() {
    if !in_own_process(
        module_path!(),
        "missing_pick_keeps_its_error_and_only_waits_for_a_present_node",
    ) {
        return;
    }
    for present in [false, true] {
        let fixture = Fixture::new();
        let (engine, _, mut payload) = pending_pick(&fixture);
        if !present {
            unplug_a();
            std::fs::remove_dir_all(root().join("sys/class/video4linux/video2")).unwrap();
        }
        let mut waiting = observe(&engine);
        let began = Instant::now();
        let reply = prepared_start(engine.clone(), picked_params()).await;
        let elapsed = began.elapsed();
        assert_eq!(reply["error"]["code"], -32003, "{reply}");
        assert_eq!(
            reply["error"]["data"]["code"], "cerastream.device.not_found",
            "{reply}"
        );
        assert_eq!(reply["error"]["message"], format!("device not found: {A}"));
        assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(waiting.try_recv().is_ok(), present, "{elapsed:?}");
        if present {
            assert!(
                (Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
                "{elapsed:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listed_pick_never_enters_the_wait() {
    if !in_own_process(module_path!(), "listed_pick_never_enters_the_wait") {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = engine_with(&fixture, vec![a]);
    let mut waiting = observe(&engine);
    assert_eq!(start(&engine, None).await, Verdict::Streams(Some(A.into())));
    assert_eq!(waiting.try_recv(), Err(oneshot::error::TryRecvError::Empty));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_start_waits_before_resolving_fixed_orientation() {
    if !in_own_process(
        module_path!(),
        "legacy_start_waits_before_resolving_fixed_orientation",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let mut params = uvc_start(&a, "fixed", Some("off"));
    params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Landscape);
    let start = engine.start(params);
    tokio::pin!(start);
    tokio::select! {
        reply = &mut start => panic!("Start finished before discovery: {reply:?}"),
        id = waiting => assert!(id.unwrap().is_none()),
    }
    list(&engine, a);
    assert_eq!(start.await.unwrap().state, StreamState::Streaming);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert!(
        timeout(Duration::from_secs(3), payload)
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_start_rejects_a_twin_reusing_the_pick_during_discovery() {
    if !in_own_process(
        module_path!(),
        "legacy_start_rejects_a_twin_reusing_the_pick_during_discovery",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut a, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let params = uvc_start(&a, "fixed", Some("off"));
    let start = engine.start(params);
    tokio::pin!(start);
    tokio::select! {
        reply = &mut start => panic!("Start finished before replacement: {reply:?}"),
        id = waiting => assert!(id.unwrap().is_none()),
    }
    replace_a_by_twin();
    a.usb_attachment = UsbAttachment::for_node(&root(), &a);
    assert!(a.usb_attachment.is_some());
    list(&engine, a);
    assert!(
        matches!(start.await, Err(EngineError::CaptureUnavailable { capture_causes, .. })
        if capture_causes == [CaptureCauseEntry { device: A.into(), cause: CaptureCause::SourceChanged }])
    );
    assert!(opened_ports().is_empty());
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untargeted_stop_ends_a_legacy_wait_without_opening_either_camera() {
    if !in_own_process(
        module_path!(),
        "untargeted_stop_ends_a_legacy_wait_without_opening_either_camera",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let start = engine.start(uvc_start(&a, "fixed", Some("off")));
    tokio::pin!(start);
    tokio::select! {
        reply = &mut start => panic!("Start finished before Stop: {reply:?}"),
        id = waiting => assert!(id.unwrap().is_none()),
    }
    let (reply, stop) = timeout(Duration::from_millis(500), async {
        tokio::join!(start, engine.stop(None))
    })
    .await
    .unwrap();
    assert!(matches!(reply, Err(EngineError::StartCancelled)));
    assert_eq!(stop.unwrap().state, StreamState::Idle);
    assert!(opened_ports().is_empty());
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_revokes_waiting_start_before_any_open() {
    if !in_own_process(module_path!(), "stop_revokes_waiting_start_before_any_open") {
        return;
    }
    let fixture = Fixture::new();
    let (engine, _, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let mut start = tokio::spawn(prepared_start(engine.clone(), picked_params()));
    let id = tokio::select! {
        reply = &mut start => panic!("Start finished before Stop: {}", reply.unwrap()),
        id = waiting => id.unwrap().unwrap(),
    };
    let stopped = engine
        .stop_targeted(id, StopCause::Operator, None)
        .await
        .unwrap();
    assert_eq!(stopped.outcome, Some(TargetedStopOutcome::NotStarted));
    let reply = timeout(Duration::from_millis(500), start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.state.not_owner",
        "{reply}"
    );
    assert!(opened_ports().is_empty());
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
}
