use super::*;
#[path = "inset_gone.rs"]
mod gone;
#[path = "inset_motion.rs"]
mod motion;
#[path = "inset_order.rs"]
mod order;

#[derive(Clone, Copy, PartialEq)]
enum During {
    Timeout,
    Stop,
    Main,
    Previous,
    PreviousThenArrival,
    Hub,
    MainHub,
    MainError,
    Replacement,
    PostedError,
    Return,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_live_inset_times_out_without_black_and_keeps_the_pair() {
    while_waiting(During::Timeout).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_the_live_inset_wait() {
    while_waiting(During::Stop).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_lost_during_inset_wait_recovers_on_previous_inset() {
    while_waiting(During::Main).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previous_inset_lost_during_wait_leaves_main_on_air() {
    while_waiting(During::Previous).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_can_still_install_after_the_previous_inset_disappears() {
    while_waiting(During::PreviousThenArrival).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_both_insets_on_one_hub_keeps_main() {
    while_waiting(During::Hub).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_replacement_reports_the_previous_pair_once_and_never_joins() {
    while_waiting(During::Replacement).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_camera_error_reverts_without_ending_the_program() {
    while_waiting(During::PostedError).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_inset_returns_after_loss_without_black() {
    while_waiting(During::Return).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_main_and_replacement_together_keeps_previous_inset() {
    while_waiting(During::MainHub).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_error_during_the_wait_ends_it_for_the_previous_inset() {
    while_waiting(During::MainError).await;
}

async fn while_waiting(case: During) {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let stage = Stage::start(2, true, false).await;
    let engine = Arc::clone(&stage.engine);
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    finish_wait(stage, engine, pair, case).await;
}

async fn finish_wait(mut stage: Stage, engine: Arc<Engine>, pair: Look, case: During) {
    let previous = engine.known_good_confirmed().unwrap().composition;
    let pad = {
        let mut inner = engine.inner.lock();
        let layout = inner
            .session
            .as_mut()
            .unwrap()
            .composition
            .as_mut()
            .unwrap();
        layout.property_writes = Some(Arc::default());
        layout.element.static_pad("sink_1").unwrap()
    };
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(rows.clone());
    let motion = if case == During::Previous {
        Some(motion::Motion::watch(&engine, &pad).await)
    } else {
        None
    };
    let (blocked, allow) = live_tail::withhold(&engine);
    engine.set_bus(cerastream_ipc::EventBus::new());
    let mut events = engine.bus.get().unwrap().subscribe();
    let owner = Arc::clone(&engine);
    let started = Instant::now();
    let worker = tokio::spawn(async move {
        let delta = json!({"attempt_id":"inset","composition":{"secondary_input_id":"third","layout":"pip-bottom-left"}});
        owner
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap()
    });
    let tail = tokio::time::timeout(Duration::from_secs(5), blocked)
        .await
        .unwrap()
        .unwrap();
    assert!(!worker.is_finished());
    if case == During::Stop {
        stop_while_waiting(&engine, worker).await;
        return;
    }
    if case == During::PreviousThenArrival {
        interrupt(During::Previous, &mut stage, &tail).await;
        rows.retain(|row| row.id != "rear");
        camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
        assert!(!worker.is_finished());
    }
    if matches!(case, During::Return | During::PreviousThenArrival) {
        let installed = Look {
            main: Some(MAIN),
            inset: Some(THIRD),
        };
        camera_pictures::expect(vec![(1, installed)]);
        let released = Instant::now();
        allow.store(true, Ordering::Release);
        let applied = worker.await.unwrap();
        println!("Inset release to Applied: {:?}", released.elapsed());
        assert_eq!(applied.phase, ConfigChangePhase::Applied, "{applied:?}");
        after_install(&mut stage, installed, rows).await;
        return;
    }
    let lost = Instant::now();
    interrupt(case, &mut stage, &tail).await;
    if let Some(trace) = &motion {
        trace.withdrawn();
    }
    let reply = tokio::time::timeout(Duration::from_secs(4), worker)
        .await
        .unwrap()
        .unwrap();
    assert_reason(case, started, lost, &reply);
    assert_reverted(&engine, &reply, previous);
    if matches!(
        case,
        During::Timeout | During::PostedError | During::Replacement
    ) {
        order::raises_no_alarm(&engine, &tail);
    }
    if case == During::Replacement {
        let frames: Vec<_> = (0..events.len())
            .map(|_| json!(events.try_recv().unwrap().params))
            .collect();
        assert_previous_status(&frames);
        GONE.lock().retain(|id| id != "third");
        let mut back = stage.rows();
        back.push(device("third", "serial-C", sizes(THIRD)));
        *engine.device_registry_guard() = registry_with_devices(back);
        stage.half_a_minute().await;
        assert_eq!(stage.viewers_see().await.unwrap(), Some(pair));
        stage.is_undone(impossible()).await.unwrap();
    }
    check_survivors(&mut stage, pair, case, motion).await;
}

async fn check_survivors(
    stage: &mut Stage,
    pair: Look,
    case: During,
    motion: Option<motion::Motion>,
) {
    stage.list();
    let settled = stage.settle().await;
    if let Some(trace) = motion {
        trace.check();
    }
    settled.unwrap();
    let expected = match case {
        During::Main | During::MainHub | During::MainError => Look::one(SECOND),
        During::Previous | During::Hub => Look::one(MAIN),
        _ => pair,
    };
    assert_eq!(stage.viewers_see().await.unwrap(), Some(expected));
    if case == During::Previous {
        stage.plug_in(SECOND, false);
        stage.settle().await.unwrap();
        camera_pictures::arrives(pair).await.unwrap();
    }
    stage.stop().await.unwrap();
}

async fn after_install(stage: &mut Stage, installed: Look, rows: Vec<DiscoveredDevice>) {
    let engine = stage.engine.clone();
    camera_pictures::arrives(installed).await.unwrap();
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    GONE.lock().push("third".into());
    stage.list();
    engine.settled_rebind_tick();
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    GONE.lock().retain(|id| id != "third");
    camera_pictures::expect(vec![(1, installed)]);
    *engine.device_registry_guard() = registry_with_devices(rows);
    stage.half_a_minute().await;
    camera_pictures::arrives(installed).await.unwrap();
    stage.stop().await.unwrap();
}

fn assert_reverted(
    engine: &Engine,
    reply: &cerastream_ipc::messages::ChangeConfigResult,
    previous: Option<CompositionConfig>,
) {
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert!(
        reply
            .reason
            .as_deref()
            .is_some_and(|why| why.contains("inset")),
        "{reply:?}"
    );
    assert_eq!(
        engine
            .inner
            .lock()
            .intent
            .intended
            .as_ref()
            .unwrap()
            .composition,
        previous
    );
    assert_eq!(engine.known_good_confirmed().unwrap().composition, previous);
}

async fn interrupt(case: During, stage: &mut Stage, tail: &gst::Element) {
    let engine = &stage.engine;
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    match case {
        During::Stop | During::Return | During::PreviousThenArrival => {
            unreachable!("handled by the caller")
        }
        During::Timeout => {}
        During::PostedError => order::fail(tail),
        During::Replacement => {
            // Concurrent Apply is refused until the first change settles.
            let edit = serde_json::from_value(encoder()).unwrap();
            assert!(matches!(
                engine.change_config(edit).await,
                Err(cerastream_ipc::EngineError::AlreadyStreaming)
            ));
        }
        During::Main | During::MainHub | During::MainError | During::Hub | During::Previous => {
            let at = if matches!(case, During::Main | During::MainHub | During::MainError) {
                MAIN
            } else {
                SECOND
            };
            stage.cameras[at].plugged = false;
            stage.expects();
            GONE.lock().push(stage.cameras[at].id.clone());
        }
    }
    if matches!(case, During::Replacement | During::Hub | During::MainHub) {
        GONE.lock().push("third".into());
    }
    // Publish one discovery snapshot, including simultaneous hub removals.
    rows.retain(|row| !GONE.lock().contains(&row.id));
    *engine.device_registry_guard() = registry_with_devices(rows);
    if matches!(case, During::Previous | During::Hub) {
        order::fail_rear(engine).await;
    }
    if case == During::MainError {
        let main = {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let mut legs = session.legs.iter();
            legs.find(|leg| leg.id == "front").unwrap().elements[0].clone()
        };
        order::fail(&main);
    }
}

async fn stop_while_waiting(
    engine: &Arc<Engine>,
    worker: tokio::task::JoinHandle<cerastream_ipc::messages::ChangeConfigResult>,
) {
    engine.clone().serving();
    let stream = engine.inner.lock().current_stream().unwrap().0;
    let request = serde_json::from_value(json!({"attempt_id":stream,"cause":"operator"})).unwrap();
    let stop = engine.stop(Some(request));
    let (stopped, result) =
        tokio::join!(stop, tokio::time::timeout(Duration::from_secs(1), worker));
    assert_eq!(
        result
            .expect("Stop must not wait for the picture timeout")
            .unwrap()
            .reason
            .as_deref(),
        Some("stopped")
    );
    assert_eq!(
        stopped.unwrap().outcome,
        Some(cerastream_ipc::messages::TargetedStopOutcome::Released)
    );
    engine.close_runner().await;
}

fn assert_previous_status(frames: &[Value]) {
    let results: Vec<_> = frames
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e["attempt_id"] == "inset" && e["phase"] != "applying" && e["type"] == "config-change"
        })
        .collect();
    assert_eq!(results.len(), 1, "{frames:?}");
    assert_eq!(results[0].1["phase"], "reverted");
    let after = &frames[results[0].0 + 1..];
    assert_eq!(
        after
            .iter()
            .filter(|e| e["type"] == "status" && e["active_encode"].is_object())
            .count(),
        1,
        "{after:?}"
    );
    let status = &after[0];
    assert_eq!(status["type"], "status");
    assert_eq!(status["state"], "streaming");
    let encode = &status["active_encode"];
    assert_eq!(encode["route_reason"], "composition");
    assert_eq!(encode["active_input"], "front");
    assert_eq!(encode["capture"]["live_inputs"], json!(["front", "rear"]));
}

fn assert_reason(
    case: During,
    started: Instant,
    lost: Instant,
    reply: &cerastream_ipc::messages::ChangeConfigResult,
) {
    match case {
        During::Timeout => {
            assert!(started.elapsed() >= Duration::from_secs(2));
            assert_eq!(
                reply.reason.as_deref(),
                Some("inset camera did not deliver a picture in time")
            );
        }
        During::MainError => {
            assert!(lost.elapsed() < Duration::from_secs(1), "{lost:?}");
            assert_eq!(
                reply.reason.as_deref(),
                Some("inset camera not needed: the main camera was lost")
            );
        }
        During::PostedError => assert_eq!(
            reply.reason.as_deref(),
            Some("inset camera failed before its first picture")
        ),
        During::Replacement | During::Hub | During::MainHub => assert_eq!(
            reply.reason.as_deref(),
            Some("inset camera disappeared before install")
        ),
        _ => {}
    }
}
