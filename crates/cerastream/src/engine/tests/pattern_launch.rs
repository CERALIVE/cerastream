use super::*;
use crate::engine::capture_rebind::idle;
use cerastream_core::preview::{PreviewActivation, PreviewEvent};

#[tokio::test]
async fn silent_cameras_give_way_in_turn_and_black_only_until_the_frame_arrives() {
    let mut matrix = two_cameras("a-cam");
    matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
    let engine = &matrix.engine;
    freeze(engine, &["a-cam", "b-cam"]);
    let (block, task) = pending(engine, "a").await;
    for next in ["b-cam", STANDBY_LEG_ID] {
        until(next, || {
            engine.capture_rebind_tick();
            !shows(engine, "a-cam") && (next == "b-cam" || shows(engine, next))
        })
        .await;
        on_air(engine, next);
    }
    pad(engine, "a").remove_probe(block);
    task.await.unwrap().unwrap();
    on_air(engine, "a");
}

fn fixture(prepare: impl Fn(&Session) + Send + Sync + 'static) -> (Arc<Engine>, StartParams) {
    let mut params = request("a");
    params.pipeline = "generic_test_pattern".into();
    params.input_id = None;
    launching(params, prepare)
}

/// A stream of two cameras that starts on a test picture.
fn camera_fixture(
    prepare: impl Fn(&Session) + Send + Sync + 'static,
) -> (Arc<Engine>, StartParams) {
    let (engine, params) = launching(request("a"), prepare);
    engine.set_test_leg_realizer(Arc::new(|pipeline, switch, id, index| {
        crate::engine::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    *engine.device_registry.lock().unwrap() =
        registry(["a-cam", "b-cam"].map(|id| camera(id, "image/jpeg")).into());
    (engine, params)
}

fn launching(
    params: StartParams,
    prepare: impl Fn(&Session) + Send + Sync + 'static,
) -> (Arc<Engine>, StartParams) {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let owner = Arc::downgrade(&engine);
    let build = params.clone();
    engine.set_test_session_factory(Arc::new(move || {
        let mut session = owner
            .upgrade()
            .unwrap()
            .build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::new(MatrixTransport {
            links_up: true,
            stop_delay: Duration::ZERO,
        });
        prepare(&session);
        Ok(session)
    }));
    (engine, params)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_follows_selected_test_picture_without_starting_the_other() {
    let (engine, params) = fixture(|_| {});
    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    engine.set_preview_publisher(tx);
    engine.start(params).await.unwrap();
    let preview = engine.preview_leg_control();
    assert!(matches!(
        preview.activate(None),
        PreviewActivation::Resumed(_)
    ));
    for (selected, idle) in [("a", "b"), ("b", "a")] {
        if selected == "b" {
            engine.switch_input(pick(selected)).await.unwrap();
        }
        on_air(&engine, selected);
        cold(&engine, idle).await;
        rx = rx.resubscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(rx.recv().await.unwrap(), PreviewEvent::Au(_)) {}
        })
        .await
        .unwrap();
    }
    preview.deactivate();
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn reselect_during_native_stop_waits_for_a_new_run() {
    let matrix = two_cameras("a-cam");
    let engine = &matrix.engine;
    let switch = pad(engine, "a").parent_element().unwrap();
    let delay = 350_000_000u64;
    switch.set_property("timeout", delay);
    engine.switch_input(pick("a")).await.unwrap();
    let queue = chain(engine, "a").remove(0);
    let bus = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .bus()
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (resume, paused) = std::sync::mpsc::channel();
    let paused = Mutex::new(paused);
    bus.set_sync_handler(move |_, msg| {
        if msg.src() == Some(queue.upcast_ref())
            && matches!(msg.view(), gst::MessageView::StateChanged(change) if change.current() == gst::State::Ready)
            && tx.try_send(()).is_ok()
        {
            let _ = paused.lock().unwrap().recv_timeout(Duration::from_secs(3));
        }
        gst::BusSyncReply::Pass
    });
    engine.switch_input(pick("b-cam")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let back = engine.switch_input(pick("a"));
    tokio::pin!(back);
    tokio::select! {
        biased;
        result = &mut back => panic!("old frame reused: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    on_air(engine, "b-cam");
    bus.unset_sync_handler();
    resume.send(()).unwrap();
    back.await.unwrap();
    on_air(engine, "a");
    assert_eq!(switch.property::<u64>("timeout"), delay);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_and_restart_cannot_inherit_a_pending_switch() {
    let (engine, params) = fixture(|_| {});
    engine.start(params.clone()).await.unwrap();
    let old = pad(&engine, "b");
    let (block, task) = pending(&engine, "b").await;
    on_air(&engine, "a");
    engine.stop(None).await.unwrap();
    engine.start(params).await.unwrap();
    old.remove_probe(block);
    assert!(task.await.unwrap().is_err());
    assert_ne!(old, pad(&engine, "b"));
    on_air(&engine, "a");
    cold(&engine, "b").await;
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_initial_picture_runs_black_reports_error_and_can_retry() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (hold, release) = std::sync::mpsc::channel();
    let (engine, params) = fixture(move |session| {
        let input = session.leg_pad("a").unwrap();
        let black = session.leg_pad(STANDBY_LEG_ID).unwrap().clone();
        let tx = tx.clone();
        let block = input
            .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
                let switch = pad.parent_element().unwrap();
                let _ = tx.try_send(switch.property::<gst::Pad>("active-pad") == black);
                gst::PadProbeReturn::Drop
            })
            .unwrap();
        hold.send(block).unwrap();
    });
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    engine.start(params).await.unwrap();
    assert!(rx.try_recv().unwrap());
    on_air(&engine, STANDBY_LEG_ID);
    cold(&engine, "a").await;
    let mut reported = false;
    while let Ok(event) = events.try_recv() {
        if let Event::Error {
            reason: Some(reason),
            ..
        } = &event.params
        {
            reported |= reason.contains("test picture a");
        }
    }
    assert!(reported);
    engine.known_good_tick();
    assert!(engine.known_good_confirmed().is_none());
    pad(&engine, "a").remove_probe(release.try_recv().unwrap());
    engine.switch_input(pick("a")).await.unwrap();
    on_air(&engine, "a");
    engine.stop(None).await.unwrap();
}

fn failures(events: &mut Rx) -> usize {
    let mut failures = 0;
    while let Ok(event) = events.try_recv() {
        failures += usize::from(
            matches!(&event.params, Event::Error { reason: Some(reason), .. }
            if reason.contains("test picture a failed to start")),
        );
    }
    failures
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_stream_can_start_on_a_test_picture_and_survives_its_failure() {
    for fails in [false, true] {
        let (engine, params) = camera_fixture(move |session| {
            if fails {
                drop_frames(session.leg_pad("a").unwrap());
            }
        });
        let bus = EventBus::new();
        let mut events = bus.subscribe();
        engine.set_bus(bus);
        engine.start(params).await.unwrap();
        on_air(&engine, if fails { STANDBY_LEG_ID } else { "a" });
        assert_eq!(failures(&mut events), usize::from(fails));
        if fails {
            let change = serde_json::from_value(serde_json::json!({"framerate": 25.0}));
            let refused = engine.change_config(change.unwrap()).await;
            assert!(
                matches!(&refused, Err(EngineError::ParamsInvalid(reason))
                    if reason.contains("pick an input")),
                "the cameras are there: {refused:?}"
            );
        }
        cold(&engine, "b").await;
        engine.switch_input(pick("a-cam")).await.unwrap();
        on_air(&engine, "a-cam");
        cold(&engine, "a").await;
        engine.stop(None).await.unwrap();
    }
}

/// A settings change builds a new graph around the picture on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_change_keeps_the_picture_and_a_failed_rollback_keeps_the_stream() {
    use cerastream_ipc::messages::{ChangeConfigParams, ConfigChangePhase};
    let refuse = Arc::new(AtomicBool::new(false));
    let refused = Arc::clone(&refuse);
    let (engine, params) = fixture(move |session| {
        if refused.load(Ordering::SeqCst) {
            drop_frames(session.leg_pad("a").unwrap());
        }
    });
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    engine.start(params).await.unwrap();
    let change = |framerate| ChangeConfigParams {
        framerate: Some(framerate),
        ..Default::default()
    };
    let applied = engine.change_config(change(25.0)).await.unwrap();
    assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
    on_air(&engine, "a");
    cold(&engine, "b").await;
    assert_eq!(failures(&mut events), 0);

    // Neither the new graph nor the restored one gets a frame of the picture.
    refuse.store(true, Ordering::SeqCst);
    let reverted = engine.change_config(change(30.0)).await.unwrap();
    assert_eq!(reverted.phase, ConfigChangePhase::Reverted, "{reverted:?}");
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    on_air(&engine, STANDBY_LEG_ID);
    cold(&engine, "a").await;
    assert_eq!(failures(&mut events), 1);
    engine.switch_input(pick("b")).await.unwrap();
    on_air(&engine, "b");
    engine.stop(None).await.unwrap();
}

/// Nothing but the teardown frees a blocked output, so it must not wait for the picture that
/// is stuck in there on its way out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_output_does_not_hold_the_stop_after_a_picture_left() {
    let (engine, params) = camera_fixture(|_| {});
    engine.start(params.clone()).await.unwrap();
    on_air(&engine, "a");
    let blocked = BlockedOutput::of(&engine);
    let owner = engine.clone();
    let leaves = tokio::spawn(async move { owner.switch_input(pick("a-cam")).await });
    until("the camera is picked", || shows(&engine, "a-cam")).await;
    stops_behind(blocked, &engine).await;
    let _ = leaves.await;
    engine.start(params).await.unwrap();
    engine.stop(None).await.unwrap();
}

async fn stops_behind(blocked: BlockedOutput, engine: &Engine) {
    let stopped = tokio::time::timeout(Duration::from_secs(10), engine.stop(None)).await;
    let state = engine.inner.lock().state;
    // A teardown that waits for the output after all can end now.
    drop(blocked);
    assert_eq!(state, StreamState::Idle, "{stopped:?}");
}

/// The end of the stream enters at the sources, and one that is stuck in its queue takes it
/// only once that lets go.
async fn stops_with_a_stuck_source(on_air_id: &str) {
    let (engine, params) = camera_fixture(|_| {});
    engine.start(params).await.unwrap();
    if on_air_id != "a" {
        engine.switch_input(pick(on_air_id)).await.unwrap();
    }
    on_air(&engine, on_air_id);
    let queue = pad(&engine, on_air_id).peer().unwrap().parent_element();
    let entry = queue.unwrap().static_pad("sink").unwrap();
    let blocked = BlockedOutput::of(&engine);
    // Busy at every look, for longer than from one frame to the next.
    let mut looks = 0;
    until("the source is stuck", || {
        looks = if idle(&entry) { 0 } else { looks + 1 };
        looks > 50
    })
    .await;
    stops_behind(blocked, &engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_output_does_not_hold_the_stop_of_a_picture_on_air() {
    stops_with_a_stuck_source("a").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_output_does_not_hold_the_stop_of_a_camera_on_air() {
    stops_with_a_stuck_source("a-cam").await;
}
