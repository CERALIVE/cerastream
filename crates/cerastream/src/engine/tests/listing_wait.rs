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

/// The error a Start whose pick is not there gives, and whether it waited first.
async fn refusal(present: bool, params: impl FnOnce(&mut StartParams)) -> (String, bool) {
    let fixture = Fixture::new();
    let (engine, a, _payload) = pending_pick(&fixture);
    if !present {
        unplug_a();
        std::fs::remove_dir_all(root().join("sys/class/video4linux/video2")).unwrap();
    }
    let mut waited = observe(&engine);
    let mut request = uvc_start(&a, "fixed", Some("off"));
    params(&mut request);
    let error = engine.start(request).await.unwrap_err();
    (error.to_string(), waited.try_recv().is_ok())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pick_never_listed_keeps_the_error_of_the_step_that_needs_it() {
    if !in_own_process(
        module_path!(),
        "a_pick_never_listed_keeps_the_error_of_the_step_that_needs_it",
    ) {
        return;
    }
    let turned = |params: &mut StartParams| {
        params.source_orientation = Some(cerastream_ipc::messages::SourceOrientation::Landscape);
    };
    let (absent, waited) = refusal(false, turned).await;
    assert!(!waited);
    assert_eq!(refusal(true, turned).await, (absent, true));
}

/// Neither Start opens the pick, so neither may be held up by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_opens_no_camera_never_waits_for_one() {
    if !in_own_process(
        module_path!(),
        "a_start_that_opens_no_camera_never_waits_for_one",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, _payload) = pending_pick(&fixture);
    let mut waited = observe(&engine);
    let mut request = uvc_start(&a, "fixed", Some("off"));
    request.pipeline = "test".into();
    let refused = engine.start(request.clone()).await;
    assert!(matches!(refused, Err(EngineError::DeviceNotFound(_))));
    request.pipeline = "libuvch264".into();
    request.input_id = Some(C.into());
    engine.start(request.clone()).await.unwrap();
    request.input_id = Some(A.into());
    let refused = engine.start(request).await;
    assert!(matches!(refused, Err(EngineError::AlreadyStreaming)));
    assert!(waited.try_recv().is_err());
    engine.stop(None).await.unwrap();
}

/// A dual-camera layout names two cameras. The second can be the late one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_waits_for_its_second_camera_too() {
    use crate::engine::composition::READY_TRIAL_SPEC;
    use cerastream_core::graph::spec::ElementSpec;
    if !in_own_process(module_path!(), "a_layout_waits_for_its_second_camera_too") {
        return;
    }
    let mut ends = Vec::new();
    for listed in [true, false] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let c = h265_camera();
        let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
        *engine.device_registry_guard() = registry_with(a.clone());
        READY_TRIAL_SPEC.lock().push((
            std::ptr::from_ref(&engine) as usize,
            ElementSpec::new("identity"),
        ));
        let mut params = uvc_start(&a, "fixed", Some("off"));
        params.composition = Some(
            serde_json::from_value(
                serde_json::json!({"secondary_input_id": C, "layout": "pip-top-right"}),
            )
            .unwrap(),
        );
        let waiting = observe(&engine);
        let start = engine.start(params);
        tokio::pin!(start);
        tokio::select! {
            reply = &mut start => panic!("Start finished before discovery: {reply:?}"),
            id = waiting => assert!(id.unwrap().is_none()),
        }
        if listed {
            list(&engine, c);
        }
        ends.push(start.await.unwrap_err().to_string());
    }
    // No RK3588 compositor here: finding both cameras is as far as this Start gets.
    assert!(!ends[0].contains(C), "{ends:?}");
    assert!(ends[1].contains(C), "{ends:?}");
}
