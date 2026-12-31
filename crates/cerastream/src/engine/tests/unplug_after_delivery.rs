use super::*;

fn hold_microphone() -> std::sync::mpsc::Sender<()> {
    let (resume, held) = std::sync::mpsc::channel();
    *microphone::ON_CLOSE.lock() = Some(Box::new(move || {
        let _ = held.recv_timeout(Duration::from_secs(30));
    }));
    resume
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_does_not_end_passthrough_on_return() {
    let name = "held_microphone_does_not_end_passthrough_on_return";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let mut audio = track();
    audio["codec"] = serde_json::json!("opus");
    let engine = stream_to(&fixture, Some("on"), audio, Some(&receiver)).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    receiver.expect_tracks(&engine);
    unplug_a();
    super::super::lost_together::passthrough_fails(&engine).await;
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(active_audio(&engine), MIC);
    plug_back_in(&engine);
    receiver.expect_tracks(&engine);
    let opens = microphone::STATE.lock().1;
    let resume = hold_microphone();
    engine.passthrough_suspend_tick_at(
        Instant::now() + Duration::from_millis(RESUME_STABLE_DWELL_MS),
    );
    super::super::change_presence::run_queued(&engine).await;
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .is_passthrough());
    assert_eq!(active_audio(&engine), "silence");
    receiver.expect_tracks(&engine);
    assert_eq!(microphone::STATE.lock().1, opens);
    heard_again(&engine, || resume.send(()).unwrap()).await;
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    receiver.expect_tracks(&engine);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_keeps_camera_on_single_rollback() {
    if in_own_process(
        module_path!(),
        "held_microphone_keeps_camera_on_single_rollback",
    ) {
        rollback_while_closing(track()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_keeps_camera_on_mix_rollback() {
    if in_own_process(
        module_path!(),
        "held_microphone_keeps_camera_on_mix_rollback",
    ) {
        rollback_while_closing(mix()).await;
    }
}

async fn rollback_while_closing(mut audio: serde_json::Value) {
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    audio["codec"] = serde_json::json!("opus");
    let (engine, _) = start_program(&fixture, &receiver, audio).await;
    receiver.expect_tracks(&engine);
    engine.known_good_tick();
    let stream = engine.inner.lock().current_stream().unwrap();
    let opens = microphone::STATE.lock().1;
    let resume = hold_microphone();
    let result = resize(&engine).await;
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_ne!(peak_luma(&engine), 16);
    assert_eq!(active_audio(&engine), "silence");
    receiver.expect_tracks(&engine);
    assert_eq!(microphone::STATE.lock().1, opens);
    heard_again(&engine, || resume.send(()).unwrap()).await;
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    receiver.expect_tracks(&engine);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_still_refuses_operator_start() {
    if !in_own_process(
        module_path!(),
        "held_microphone_still_refuses_operator_start",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let mut audio = track();
    audio["codec"] = serde_json::json!("opus");
    let (engine, camera) = start_program(&fixture, &receiver, audio).await;
    receiver.expect_tracks(&engine);
    let params = engine.inner.lock().current_params.clone().unwrap();
    let opens = microphone::STATE.lock().1;
    let resume = hold_microphone();
    engine.stop(None).await.unwrap();
    discovery_lists(&engine, vec![camera, microphone()]);
    let error = engine.start(params).await.unwrap_err();
    assert!(matches!(error, EngineError::ParamsInvalid(reason)
        if reason.starts_with("audio-device-unavailable:")));
    assert_eq!(microphone::STATE.lock().1, opens);
    resume.send(()).unwrap();
    engine.kept_capture.workers_finished();
    receiver.expect_closed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_keeps_single_input_standby_on_air() {
    if in_own_process(
        module_path!(),
        "held_microphone_keeps_single_input_standby_on_air",
    ) {
        lose_camera_with_closing_mic(track()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_microphone_keeps_mixed_input_standby_on_air() {
    if in_own_process(
        module_path!(),
        "held_microphone_keeps_mixed_input_standby_on_air",
    ) {
        lose_camera_with_closing_mic(mix()).await;
    }
}

async fn lose_camera_with_closing_mic(mut audio: serde_json::Value) {
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    audio["codec"] = serde_json::json!("opus");
    let engine = stream_to(&fixture, Some("on"), audio, Some(&receiver)).await;
    receiver.expect_tracks(&engine);
    let stream = engine.inner.lock().current_stream().unwrap();
    let opens = microphone::STATE.lock().1;
    let resume = hold_microphone();
    unplug_a();
    discovery_lists(&engine, vec![]);
    super::super::lost_together::passthrough_fails(&engine).await;
    assert!(engine
        .kept_capture
        .mic_busy(AudioBackend::Pipewire, MIC, "alsa_input.camera-a"));
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(peak_luma(&engine), 16);
    assert_eq!(sound(&engine).lock().actual_pad(), "silence");
    receiver.expect_tracks(&engine);

    discovery_lists(&engine, vec![microphone()]);
    {
        let branch = sound(&engine);
        let registry = engine.device_registry_guard();
        let mut branch = branch.lock();
        assert!(branch.device_present(&registry));
        assert!(!branch.observed_healthy(&registry));
        drop(registry);
        assert!(branch.rebuild().is_err());
    }
    assert_eq!(microphone::STATE.lock().1, opens);
    resume.send(()).unwrap();
    engine.kept_capture.workers_finished();
    heard_again(&engine, || {}).await;
    receiver.expect_tracks(&engine);
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
}

fn peak_luma(engine: &Engine) -> u8 {
    let switch = {
        let inner = engine.inner.lock();
        inner.session.as_ref().unwrap().switch.clone().unwrap()
    };
    let pad = switch.static_pad("src").unwrap().peer().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let frame = info.buffer().unwrap().map_readable().unwrap();
        // The 4:3 test camera has black margins in a widescreen program.
        // Sample across the luma plane, not just its top left corner.
        let peak = frame[..frame.len() / 2].iter().step_by(64).max().unwrap();
        send.send(*peak).unwrap();
        gst::PadProbeReturn::Remove
    })
    .unwrap();
    recv.recv_timeout(Duration::from_secs(3)).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_keeps_delivering_after_unplug() {
    if in_own_process(module_path!(), "trial_keeps_delivering_after_unplug") {
        unplug_after_delivery(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_delivering_after_unplug() {
    if in_own_process(module_path!(), "rollback_keeps_delivering_after_unplug") {
        unplug_after_delivery(true).await;
    }
}

async fn start_program(
    fixture: &Fixture,
    receiver: &Receiver,
    audio: serde_json::Value,
) -> (Arc<Engine>, DiscoveredDevice) {
    register_microphone();
    let mut camera = bench(fixture.root());
    camera.caps_entries.push(
        CapsEntry::new("video/x-h264")
            .dims(852, 480)
            .framerate("30/1"),
    );
    camera.caps_summary = CapsSummary::from_entries(&camera.caps_entries);
    let mut params = uvc_start(&camera, "fixed", Some("off"));
    params.resolution = Some("852x480".into());
    params.audio = Some(serde_json::from_value(audio).unwrap());
    let engine = Arc::new(program_engine(fixture, &mut params, Some(receiver)));
    discovery_lists(&engine, vec![camera.clone(), microphone()]);
    engine.start(params).await.unwrap();
    discovery_lists(&engine, vec![microphone()]);
    (engine, camera)
}

async fn unplug_after_delivery(rollback: bool) {
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let (engine, _) = start_program(&fixture, &receiver, track()).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    receiver.expect_tracks(&engine);
    engine.known_good_tick();
    let accepted = || engine.known_good_confirmed().unwrap().resolution.unwrap();
    assert_eq!(accepted(), "852x480");

    // A 4K output no longer requires 4K capture. Fail only the trial build.
    if rollback {
        super::super::rollback_loss::reject_candidate(&engine);
    }
    let size = if rollback { "3840x2160" } else { "1920x1080" };
    let (entered, at_gate) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.program_delivery_barrier.lock() = Some((entered, held));
    let worker = engine.clone();
    let change = tokio::spawn(async move {
        let edit = serde_json::json!({"resolution": size});
        worker
            .change_config(serde_json::from_value(edit).unwrap())
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(15), at_gate)
        .await
        .unwrap()
        .unwrap();
    receiver.expect_tracks(&engine);
    let camera_y = peak_luma(&engine);
    assert_ne!(camera_y, 16);
    let pipeline = {
        let inner = engine.inner.lock();
        assert_eq!(inner.rebuild.restoring, rollback);
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, A);
        assert_eq!(
            session.active_encode().resolution,
            if rollback { "852x480" } else { size }
        );
        session.pipeline.clone()
    };
    let source = BUS.lock().as_ref().unwrap().last_open.upgrade().unwrap();
    unplug_a();
    discovery_lists(&engine, vec![]);
    // A replacement cannot be assumed to start. Only the installed graph
    // can carry standby and reopen the camera in this run.
    engine.set_test_session_factory(Arc::new(|| {
        Err(EngineError::Internal("replacement unavailable".into()))
    }));
    gst::element_error!(source, gst::ResourceError::Read, ("camera unplugged"));
    resume.send(()).unwrap();
    let reply = change.await.unwrap();
    assert_eq!(reply.state, StreamState::Streaming, "{reply:?}");
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        pipeline,
        "{reply:?}"
    );
    if rollback {
        stands_by_without_a(&engine, &reply, "rollback");
    } else {
        assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
        assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
        assert!(reply.locked_size.is_none());
    }
    assert_eq!(accepted(), "852x480");
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(waiting(&engine).0, [A]);
    receiver.expect_tracks(&engine);
    assert_eq!(peak_luma(&engine), 16);
    plug_back_in(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    receiver.expect_tracks(&engine);
    assert_eq!(peak_luma(&engine), camera_y);
    engine.known_good_tick();
    assert_eq!(accepted(), "852x480");
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    engine.stop(None).await.unwrap();
    assert_eq!(engine.inner.lock().state, StreamState::Idle);
    receiver.expect_closed();
    receiver.check_timeline();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unplug_before_handover_keeps_prior_program_when_standby_launch_stalls() {
    let name = "unplug_before_handover_keeps_prior_program_when_standby_launch_stalls";
    if in_own_process(module_path!(), name) {
        failed_restore(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_rollback_skips_even_listed_camera_and_mix_inputs() {
    let name = "failed_rollback_skips_even_listed_camera_and_mix_inputs";
    if in_own_process(module_path!(), name) {
        failed_restore(true).await;
    }
}

fn assert_reverted_without_idle(
    mut events: tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::events::EventEnvelope>>,
) {
    let mut phases = Vec::new();
    while !events.is_empty() {
        match &events.try_recv().unwrap().params {
            Event::Status { state, .. } => assert_ne!(*state, StreamState::Idle),
            Event::ConfigChange { phase, .. } => phases.push(*phase),
            _ => {}
        }
    }
    assert_eq!(
        phases,
        [ConfigChangePhase::Applying, ConfigChangePhase::Reverted]
    );
}

async fn failed_restore(listed: bool) {
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let audio = if listed { mix() } else { track() };
    let (engine, camera) = start_program(&fixture, &receiver, audio).await;
    receiver.expect_tracks(&engine);
    engine.known_good_tick();
    let known = engine.known_good_confirmed().unwrap();
    assert_eq!(known.resolution.as_deref(), Some("852x480"));
    let stream = engine.inner.lock().current_stream().unwrap();
    let generation = engine.inner.lock().counter;
    let bus = EventBus::new();
    let events = bus.subscribe();
    engine.set_bus(bus);
    let owner = Arc::downgrade(&engine);
    let dropped = Arc::new(AtomicUsize::new(0));
    let drops = dropped.clone();
    let (send, seen) = std::sync::mpsc::channel();
    let count = AtomicUsize::new(0);
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().unwrap();
        let restoring = engine.inner.lock().rebuild.restoring;
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            assert!(!restoring);
            assert!(engine.inner.lock().session.is_none());
            discovery_lists(&engine, vec![camera.clone(), microphone()]);
            if !listed {
                unplug_a();
                microphone::STATE.lock().0 = true;
                discovery_lists(&engine, vec![]);
            }
            return Err(EngineError::Internal("candidate refused".into()));
        }
        assert!(restoring);
        *engine.test_session_factory.lock() = None;
        if listed {
            send.send((opened_ports(), microphone::STATE.lock().1, None))
                .unwrap();
            return Err(EngineError::Internal(
                "unattributed rollback failure".into(),
            ));
        }
        let rollback = engine.build_session_with_audio_backend(&known, AudioBackend::Pipewire)?;
        assert_eq!(rollback.active, STANDBY_LEG_ID);
        assert!(!rollback.legs.iter().any(|leg| leg.is_capture));
        let source = rollback.leg_pad(STANDBY_LEG_ID).unwrap().peer().unwrap();
        let drops = drops.clone();
        source
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                drops.fetch_add(1, Ordering::SeqCst);
                gst::PadProbeReturn::Drop
            })
            .unwrap();
        send.send((
            opened_ports(),
            microphone::STATE.lock().1,
            Some(rollback.liveness.clone()),
        ))
        .unwrap();
        Ok(rollback)
    }));
    let (entered, at_gate) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.program_delivery_barrier.lock() = Some((entered, held));
    let worker = engine.clone();
    let mut change = tokio::spawn(async move { resize(&worker).await });
    tokio::select! {
        result = &mut change => panic!("lost the retained program before delivery: {result:?}"),
        gate = at_gate => gate.unwrap(),
    }
    let (opens, microphones, stalled) = seen.try_recv().unwrap();
    if let Some(link) = stalled {
        assert!(dropped.load(Ordering::SeqCst) > 0);
        assert_eq!(link.count(), 0);
    }
    assert_eq!(engine.inner.lock().counter, generation + 1);
    assert!(engine.inner.lock().rebuild.device_free);
    assert_eq!(opened_ports(), opens);
    assert_eq!(microphone::STATE.lock().1, microphones);
    assert_eq!(sound(&engine).lock().actual_pad(), "silence");
    if listed {
        unplug_a();
        discovery_lists(&engine, vec![]);
    }
    receiver.expect_tracks(&engine);
    assert_eq!(peak_luma(&engine), 16);
    resume.send(()).unwrap();
    let reply = change.await.unwrap();
    stands_by_without_a(&engine, &reply, "last producer");
    assert_eq!(reply.reason.as_deref(), Some("no_camera"));
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    assert_eq!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .encode_resolution,
        "852x480"
    );
    receiver.expect_tracks(&engine);
    assert_eq!(peak_luma(&engine), 16);
    assert_reverted_without_idle(events);
    return_inputs(&engine, &receiver).await;
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
    receiver.check_timeline();
}

async fn return_inputs(engine: &Engine, receiver: &Receiver) {
    let interface = plug("5-1", "5", "9", SERIAL, false);
    let back = discovered(A, "5-1", &interface);
    discovery_lists(engine, vec![back.clone()]);
    engine.capture_rebind_tick();
    assert_eq!(active_input(engine).as_deref(), Some(A));
    receiver.expect_tracks(engine);
    assert_ne!(peak_luma(engine), 16);
    assert_eq!(sound(engine).lock().actual_pad(), "silence");
    heard_again(engine, || {
        microphone::STATE.lock().0 = false;
        discovery_lists(engine, vec![back, microphone()]);
    })
    .await;
    assert_eq!(sound(engine).lock().actual_pad(), "device");
    receiver.expect_tracks(engine);
}
