use super::*;
use crate::engine::config_change_tests::kept_link::Receiver;
use cerastream_ipc::messages::{ChangeReceipt, PictureShape};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loss_after_applying_keeps_confirmed_original() {
    loss_after_applying(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loss_after_applying_keeps_unconfirmed_original() {
    loss_after_applying(true).await;
}

// A playing trial without send proof remains live but not accepted.
async fn leave_unconfirmed_trial(engine: &Arc<Engine>, record: &Recorder) {
    let (at, proceed) = outcomes::pause(engine);
    let worker = engine.clone();
    let trial = tokio::spawn(async move { outcomes::edit(&worker).await });
    timeout(Duration::from_secs(5), at).await.unwrap().unwrap();
    let (send, held) = std::sync::mpsc::channel();
    *record.hold.lock() = Some(held);
    proceed.send(()).unwrap();
    timeout(Duration::from_secs(2), record.waiting.notified())
        .await
        .unwrap();
    let reply = trial.await.unwrap();
    send.send(()).unwrap();
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
}

async fn loss_after_applying(unconfirmed: bool) {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    *record.scene.lock() = Scene::Open;
    let mut first = params("none");
    first.picture_shape = Some(PictureShape::Widescreen);
    engine.start(first).await.unwrap();
    record.confirm(&engine).await;
    let good = engine.known_good_confirmed().unwrap();
    let stream = engine.inner.lock().current_stream().unwrap().0;
    if unconfirmed {
        leave_unconfirmed_trial(&engine, &record).await;
    }
    let film = record.last();
    record.until(|| !film.bytes.lock().is_empty()).await;
    let pipeline = film.pipeline.upgrade().unwrap();
    let rate = if unconfirmed { 25.0 } else { 30.0 };
    assert_eq!(air(&engine).unwrap().rate, Some(rate));
    assert_eq!(engine.inner.lock().intent.unconfirmed, unconfirmed);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.applying_barrier.lock() = Some((entered, held));
    let events = bus.subscribe();
    let edit = serde_json::from_value(json!({
        "resolution":"1920x1080","stream_id":stream,"attempt_id":"resize","receipt":true
    }))
    .unwrap();
    let receipt = || {
        engine
            .inner
            .lock()
            .stop_ledger
            .change
            .receipts
            .lookup(&stream, "resize")
    };
    let worker = engine.clone();
    let change = tokio::spawn(async move { worker.change_config(edit).await.unwrap() });
    timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt(), ChangeReceipt::Pending);
    let camera = pipeline.by_name("capleg:rear:0").unwrap();
    gst::element_error!(camera, gst::ResourceError::Read, ("unplugged"));
    record
        .until(|| film.program.lock().ends_with(&[16; 4]))
        .await;
    resume.send(()).unwrap();
    let reply = change.await.unwrap();
    let expected = check_terminal(unconfirmed, reply, events);
    assert_eq!(receipt(), expected);
    let sent = film.bytes.lock().len();
    record.until(|| film.bytes.lock().len() > sent).await;
    let live = air(&engine).unwrap();
    assert_eq!(live.active, "standby");
    assert_eq!(live.down, ["rear"]);
    assert_eq!(live.rate, Some(rate));
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        pipeline
    );
    assert_eq!(engine.inner.lock().current_stream().unwrap().0, stream);
    assert_eq!(engine.inner.lock().intent.unconfirmed, unconfirmed);
    assert_eq!(engine.known_good_confirmed(), Some(good));
    engine.stop(None).await.unwrap();
    assert_eq!(engine.inner.lock().state, StreamState::Idle);
    assert_eq!(receipt(), expected);
}

fn check_terminal(
    unconfirmed: bool,
    reply: ChangeConfigResult,
    mut events: tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::events::EventEnvelope>>,
) -> ChangeReceipt {
    let (phase, reason, locked_size) = if unconfirmed {
        (
            ConfigChangePhase::RollbackFailed,
            "picture_unconfirmed_live",
            None,
        )
    } else {
        (
            ConfigChangePhase::Reverted,
            "no_camera",
            Some("1280x720".to_owned()),
        )
    };
    assert_eq!(reply.state, StreamState::Streaming);
    assert_eq!(reply.phase, phase);
    assert_eq!(reply.reason.as_deref(), Some(reason));
    assert_eq!(reply.locked_size, locked_size);
    let mut phases = Vec::new();
    while !events.is_empty() {
        if let Event::ConfigChange {
            attempt_id,
            phase,
            reason,
            ..
        } = &events.try_recv().unwrap().params
        {
            assert_eq!(attempt_id, "resize");
            phases.push((*phase, reason.clone()));
        }
    }
    assert_eq!(
        phases,
        [(ConfigChangePhase::Applying, None), (phase, reply.reason)]
    );
    ChangeReceipt::Settled {
        phase,
        reason: Some(reason.into()),
        locked_size,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loss_during_preflight_keeps_the_original_standby() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let film = record.last();
    let pipeline = film.pipeline.upgrade().unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.rollback_proof_barrier.lock() = Some((entered, held));
    let worker = engine.clone();
    let change = tokio::spawn(async move {
        let edit = serde_json::from_value(json!({"framerate": 25})).unwrap();
        worker.change_config(edit).await
    });
    timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    engine.set_test_session_factory(Arc::new(|| {
        Err(EngineError::Internal("replacement unavailable".into()))
    }));
    let camera = pipeline.by_name("capleg:rear:0").unwrap();
    gst::element_error!(camera, gst::ResourceError::Read, ("unplugged"));
    record
        .until(|| film.program.lock().ends_with(&[16; 4]))
        .await;
    resume.send(()).unwrap();
    let result = change.await.unwrap();
    assert!(
        matches!(result, Err(EngineError::ParamsInvalid(_))),
        "{result:?}"
    );
    let bytes = film.bytes.lock().len();
    record.until(|| film.bytes.lock().len() > bytes).await;
    assert_eq!(air(&engine).unwrap().active, "standby");
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spare_eos_queued_before_the_first_send_still_reverts() {
    let f = Fixture::new();
    let t = Trial::start(&f, false, 0, true).await;
    t.black_before_send().await;
    let pipeline = t.film.pipeline.upgrade().unwrap();
    let rear = pipeline.by_name("capleg:rear:0").unwrap();
    let queue = pipeline.by_name("capleg:rear:2").unwrap();
    let tail = queue.static_pad("src").unwrap();
    // Hold EOS after it enters the queue but before the tail posts its
    // capture error. The blocked send completes in that exact interval.
    let queued = Arc::new(Notify::new());
    let signal = queued.clone();
    let block = tail
        .add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Eos)
                {
                    signal.notify_one();
                    return gst::PadProbeReturn::Ok;
                }
                gst::PadProbeReturn::Pass
            },
        )
        .unwrap();
    assert!(rear
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    timeout(Duration::from_secs(2), queued.notified())
        .await
        .unwrap();
    assert!(t.film.bytes.lock().is_empty());
    t.release.unwrap().send(()).unwrap();
    t.record
        .until(|| {
            let inner = t.engine.inner.lock();
            inner.session.as_ref().unwrap().liveness.count() > 0
        })
        .await;
    tail.remove_probe(block);
    let reply = t.change.await.unwrap();
    let restored = air(&t.engine).unwrap();
    t.engine.stop(None).await.unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(reply.reason.as_deref(), Some("no_camera"));
    assert_eq!(restored.active, "front");
    assert_eq!(restored.rate, Some(30.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn black_sent_before_spare_eos_keeps_the_same_cut() {
    let f = Fixture::new();
    let t = Trial::start(&f, false, 0, true).await;
    let black = t.black_before_send().await;
    t.engine.set_test_session_factory(Arc::new(|| {
        Err(EngineError::Internal("replacement unavailable".into()))
    }));
    t.release.unwrap().send(()).unwrap();
    t.record
        .until(|| {
            let inner = t.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let sample = session.gate_sample();
            let state = session.picture.graph.state.lock();
            sample.satisfied() && session.picture.proved(&state)
        })
        .await;
    let rear = t
        .film
        .pipeline
        .upgrade()
        .unwrap()
        .by_name("capleg:rear:0")
        .unwrap();
    assert!(rear
        .static_pad("src")
        .unwrap()
        .push_event(gst::event::Eos::new()));
    let reply = t.change.await.unwrap();
    assert_eq!(reply.state, StreamState::Streaming, "{reply:?}");
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert_eq!(air(&t.engine).unwrap().since, black.since);
    let before = t.film.bytes.lock().len();
    t.record.until(|| t.film.bytes.lock().len() > before).await;
    t.engine.stop(None).await.unwrap();
    assert!(decoded_luma(&t.film.bytes.lock(), "mpegts").ends_with(&[0, 0]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn losing_the_warming_spare_keeps_delivered_black() {
    lose_both("front", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn batched_losses_keep_the_producer_in_either_open_order() {
    for selected in ["front", "rear"] {
        lose_both(selected, false).await;
    }
}

async fn lose_both(selected: &str, separate: bool) {
    let f = Fixture::new();
    let receiver = Receiver::listen();
    let (mut engine, record) = setup_cameras(&f, &["front", "rear"], false);
    let srt = Engine::new(Config::default(), HardwareKind::Generic)
        .make_transport_unconnected()
        .unwrap();
    f.set_transport(Arc::get_mut(&mut engine).unwrap(), srt);
    *record.scene.lock() = Scene::Open;
    let mut first = params("default");
    first.input_id = Some(selected.into());
    first.srt.port = receiver.port;
    engine.start(first).await.unwrap();
    receiver.expect_tracks(&engine);
    engine.known_good_tick();
    let known = engine.known_good_confirmed().unwrap();
    let stream = engine.inner.lock().current_stream().unwrap();
    if separate {
        *record.scene.lock() = Scene::NoRear;
    }
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.program_delivery_barrier.lock() = Some((entered, held));
    let worker = engine.clone();
    let change = tokio::spawn(async move { outcomes::edit(&worker).await });
    timeout(Duration::from_secs(8), ready)
        .await
        .unwrap()
        .unwrap();
    let film = record.last();
    let pipeline = film.pipeline.upgrade().unwrap();
    receiver.expect_tracks(&engine);
    assert_eq!(air(&engine).unwrap().active, selected);
    engine.set_test_session_factory(Arc::new(|| {
        Err(EngineError::Internal("replacement unavailable".into()))
    }));
    *engine.device_registry_guard() = registry_with_devices(vec![]);
    let lose = |id| {
        let camera = pipeline.by_name(&format!("capleg:{id}:0")).unwrap();
        gst::element_error!(camera, gst::ResourceError::Read, ("unplugged"));
    };
    lose("front");
    if separate {
        resume.send(()).unwrap();
        timeout(Duration::from_secs(2), async {
            while !film.program.lock().ends_with(&[16, 16]) {
                record.group.notified().await;
            }
        })
        .await
        .unwrap();
        receiver.expect_tracks(&engine);
        assert_eq!(air(&engine).unwrap().down, ["front"]);
        assert!(!change.is_finished());
        lose("rear");
    } else {
        lose("rear");
        resume.send(()).unwrap();
    }
    let reply = change.await.unwrap();
    assert_eq!(reply.state, StreamState::Streaming, "{reply:?}");
    assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert!(reply.locked_size.is_none());
    assert_eq!(air(&engine).unwrap().active, "standby");
    assert_eq!(air(&engine).unwrap().down.len(), 2);
    receiver.expect_tracks(&engine);
    assert!(film.program.lock().ends_with(&[16; 4]));
    *record.scene.lock() = Scene::Open;
    *engine.device_registry_guard() = registry_with_devices(vec![camera("rear")]);
    timeout(Duration::from_secs(5), async {
        while !film.program.lock().ends_with(&[235; 4]) {
            engine.capture_rebind_tick();
            record.group.notified().await;
        }
    })
    .await
    .unwrap();
    receiver.expect_tracks(&engine);
    assert_eq!(air(&engine).unwrap().active, "rear");
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        pipeline
    );
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    engine.known_good_tick();
    assert_eq!(engine.known_good_confirmed().unwrap(), known);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
    receiver.check_timeline();
}
