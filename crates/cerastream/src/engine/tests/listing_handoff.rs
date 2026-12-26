use super::*;

async fn replace_at_handoff(listed: bool) {
    let fixture = Fixture::new();
    let (engine, mut a, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let (entered, handoff) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.start_meter_barrier.lock() = Some((entered, held));
    let mut start = tokio::spawn(prepared_start(engine.clone(), picked_params()));
    timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    if listed {
        list(&engine, a.clone());
    } else {
        std::fs::remove_dir_all(root().join("sys/class/video4linux/video2")).unwrap();
    }
    let reply = tokio::select! {
        result = &mut start => {
            assert!(!listed, "a listed pick must reach handoff");
            result.unwrap()
        }
        result = handoff => {
            result.unwrap();
            replace_a_by_twin();
            std::fs::create_dir_all(root().join("sys/class/video4linux/video2")).unwrap();
            if !listed {
                std::os::unix::fs::symlink(root().join("sys/devices/usb5/5-1/5-1:1.0"),
                    root().join("sys/class/video4linux/video2/device")).unwrap();
            }
            let replacement = UsbAttachment::for_node(&root(), &a);
            assert!(replacement.is_some() && replacement != a.usb_attachment);
            a.usb_attachment = replacement;
            list(&engine, a);
            resume.send(()).unwrap();
            start.await.unwrap()
        }
    };
    if reply["result"]["state"] == "streaming" {
        engine.stop(None).await.unwrap();
    }
    assert!(
        !opened_ports().contains(&Some("twin at 5-1")),
        "{reply} {:?}",
        opened_ports()
    );
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    if listed {
        assert_eq!(
            reply["error"]["data"]["capture_causes"],
            serde_json::json!([{"device": A, "cause": "source-changed"}]),
            "{reply}"
        );
    } else {
        assert_eq!(
            reply["error"]["data"]["code"], "cerastream.device.not_found",
            "{reply}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovered_pick_cannot_be_replaced_during_audio_handoff() {
    if in_own_process(
        module_path!(),
        "discovered_pick_cannot_be_replaced_during_audio_handoff",
    ) {
        replace_at_handoff(true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vanished_pick_cannot_be_replaced_during_audio_handoff() {
    if in_own_process(
        module_path!(),
        "vanished_pick_cannot_be_replaced_during_audio_handoff",
    ) {
        replace_at_handoff(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_backend_reload_finishes_before_the_pick_is_listed() {
    if !in_own_process(
        module_path!(),
        "idle_backend_reload_finishes_before_the_pick_is_listed",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, _payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let start = tokio::spawn(prepared_start(engine.clone(), picked_params()));
    timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    let config =
        serde_json::from_value(serde_json::json!({"audio":{"backend":"pipewire"}})).unwrap();
    let applied = timeout(
        Duration::from_millis(750),
        engine.reload_config_impl(config),
    )
    .await
    .expect("idle reload blocked behind camera discovery")
    .unwrap();
    assert_eq!(
        applied.applies,
        Some(cerastream_ipc::messages::ReloadApplies::NextSession)
    );
    assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Pipewire);
    assert!(engine.inner.lock().vacant());
    assert!(opened_ports().is_empty());
    list(&engine, a);
    let reply = start.await.unwrap();
    assert_eq!(reply["result"]["state"], "streaming", "{reply}");
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_the_queue_between_discovery_and_claim() {
    if !in_own_process(
        module_path!(),
        "stop_interrupts_the_queue_between_discovery_and_claim",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, a, mut payload) = pending_pick(&fixture);
    let waiting = observe(&engine);
    let start = engine.start(uvc_start(&a, "fixed", Some("off")));
    tokio::pin!(start);
    tokio::select! {
        reply = &mut start => panic!("early Start: {reply:?}"),
        id = waiting => assert!(id.unwrap().is_none()),
    }
    let guard = engine
        .lifecycle
        .try_lock()
        .expect("discovery holds no permit");
    list(&engine, a);
    assert!(timeout(Duration::from_millis(100), &mut start)
        .await
        .is_err());
    let stop = engine.stop(None);
    tokio::pin!(stop);
    tokio::select! {
        result = &mut stop => panic!("Stop must still need custody: {result:?}"),
        result = timeout(Duration::from_millis(500), start) =>
            assert!(matches!(result, Ok(Err(EngineError::StartCancelled)))),
    }
    drop(guard);
    assert_eq!(stop.await.unwrap().state, StreamState::Idle);
    assert!(opened_ports().is_empty());
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
}

/// One camera can have two nodes. Holding the picked one must not cost the Start its
/// other node as a spare.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picks_other_node_stays_a_spare() {
    if !in_own_process(module_path!(), "a_picks_other_node_stays_a_spare") {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    has_two_inputs("5-1");
    let other = discovered(C, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"));
    let engine = engine_with(&fixture, vec![a.clone(), other]);
    engine
        .start(uvc_start(&a, "fixed", Some("off")))
        .await
        .unwrap();
    let captures: Vec<_> = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        let captures = legs.iter().filter(|leg| leg.is_capture);
        captures.map(|leg| leg.id.clone()).collect()
    };
    assert_eq!(captures, [A, C]);
    engine.stop(None).await.unwrap();
}

/// The pick was already listed when Start was pressed, so nothing waits. Its node can
/// still pass to another camera while the audio is handed over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listed_pick_cannot_be_replaced_during_audio_handoff() {
    if !in_own_process(
        module_path!(),
        "listed_pick_cannot_be_replaced_during_audio_handoff",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, mut a, mut payload) = pending_pick(&fixture);
    list(&engine, a.clone());
    let mut waiting = observe(&engine);
    let (entered, handoff) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.start_meter_barrier.lock() = Some((entered, held));
    let start = tokio::spawn(prepared_start(engine.clone(), picked_params()));
    timeout(Duration::from_secs(1), handoff)
        .await
        .unwrap()
        .unwrap();
    replace_a_by_twin();
    a.usb_attachment = UsbAttachment::for_node(&root(), &a);
    list(&engine, a);
    resume.send(()).unwrap();
    let reply = start.await.unwrap();
    if reply["result"]["state"] == "streaming" {
        engine.stop(None).await.unwrap();
    }
    assert_eq!(
        reply["error"]["data"]["capture_causes"],
        serde_json::json!([{"device": A, "cause": "source-changed"}]),
        "{reply} {:?}",
        opened_ports()
    );
    assert!(!opened_ports().contains(&Some("twin at 5-1")));
    assert_eq!(payload.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert!(waiting.try_recv().is_err());
}
