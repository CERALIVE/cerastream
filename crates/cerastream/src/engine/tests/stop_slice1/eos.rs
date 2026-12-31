use super::*;
use gstreamer_app as gst_app;

mod gated_pipeline {
    use super::*;

    #[derive(Default)]
    pub struct Pipeline {
        pub(super) send: parking_lot::Mutex<Option<(Hold, mpsc::Sender<bool>)>>,
        pub(in super::super) closing: parking_lot::Mutex<Option<Hold>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Pipeline {
        const NAME: &'static str = "CerastreamStopTestGatedPipeline";
        type Type = super::GatedPipeline;
        type ParentType = gst::Pipeline;
    }

    impl ObjectImpl for Pipeline {}
    impl GstObjectImpl for Pipeline {}
    impl BinImpl for Pipeline {}
    impl PipelineImpl for Pipeline {}

    impl ElementImpl for Pipeline {
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToNull {
                let hold = self.closing.lock().take();
                if let Some((entered, release)) = hold {
                    entered.send(()).unwrap();
                    let _opened = release.recv();
                }
            }
            self.parent_change_state(step)
        }

        fn send_event(&self, event: gst::Event) -> bool {
            if event.type_() != gst::EventType::Eos {
                return self.parent_send_event(event);
            }
            let gate = self.send.lock().take();
            if let Some(((entered, release), exited)) = gate {
                entered.send(()).unwrap();
                let _released = release.recv();
                let sent = self.parent_send_event(event);
                exited.send(sent).unwrap();
                return sent;
            }
            self.parent_send_event(event)
        }
    }
}

glib::wrapper! {
    pub struct GatedPipeline(ObjectSubclass<gated_pipeline::Pipeline>)
        @extends gst::Pipeline, gst::Bin, gst::Element, gst::Object;
}

/// The gate lives outside the runtime so ordinary runtime Drop is also tested.
/// On failure the controller still releases the native call and joins the runtime.
#[test]
fn stop_quarantines_a_blocked_eos_send_without_holding_runtime_shutdown() {
    gst::init().unwrap();
    let pipeline: GatedPipeline = glib::Object::new();
    let (gate, (entered, release)) = seam();
    let (exited, send_done) = mpsc::channel();
    *pipeline.imp().send.lock() = Some((gate, exited));
    let (finished, shutdown) = mpsc::channel();
    std::thread::scope(|scope| {
        let runtime = scope.spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (engine, _, server) = setup();
                let (id, _eos) = install_playing(&engine, pipeline.upcast_ref(), false).await;
                let (mut observer, _) = observe(&server).await;
                let mut stop = Peer::connect(&server).await;
                stop.send("stop", json!({"attempt_id": id, "cause": "operator"}))
                    .await;
                reached(entered).await;
                let end = timeout(
                    4 * Duration::from_millis(crate::engine::teardown::DRAIN_EOS_MS),
                    until(&mut observer, |frame| frame["last_end"]["stream_id"] == id),
                )
                .await
                .expect("Stop did not publish an end while native EOS dispatch was blocked");
                assert_end(&end, &id, "quarantined", "operator");
                assert_view(&end, "stopping", Some(&id), false);
                assert_eq!(stop.next().await["result"]["outcome"], "quarantined");
                assert_start_fenced(&mut stop).await;
            });
            drop(runtime);
            finished.send(()).unwrap();
        });
        let stopped_while_held = shutdown.recv_timeout(BOUND);
        drop(release);
        let exited = send_done.recv_timeout(BOUND);
        let result = runtime.join();
        pipeline.set_state(gst::State::Null).unwrap();
        result.unwrap();
        exited.expect("the EOS call exited after the gate opened");
        stopped_while_held.expect("the runtime waited on the blocked EOS call");
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_releases_after_eos_reaches_the_playing_sink() {
    check_release(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_releases_after_a_late_sink_eos_misses_the_drain_deadline() {
    check_release(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnecting_the_stop_caller_does_not_cancel_eos_or_release() {
    check_release(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_quarantines_a_blocked_sink_probe_without_requesting_null() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), true).await;
    let (hold, (entered, release)) = seam();
    let sink = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .program_sink
        .clone();
    crate::engine::teardown::SINK_PROBE_HOLDS
        .lock()
        .push((sink, hold));
    let (closing, (at_null, allow_null)) = seam();
    *pipeline.imp().closing.lock() = Some(closing);
    let (mut observer, _) = observe(&server).await;
    let mut peer = Peer::connect(&server).await;
    peer.send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(entered).await;
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    let null_while_blocked = at_null.try_recv().is_ok();
    drop(release);
    drop(allow_null);
    pipeline.set_state(gst::State::Null).unwrap();
    assert_end(
        &end.expect("blocked sink observation held the end"),
        &id,
        "quarantined",
        "operator",
    );
    assert!(
        !null_while_blocked,
        "NULL raced with the native observation"
    );
}

/// A real source keeps its stream lock while the encoder holds its picture, so
/// the EOS send outlasts its cutoff. Start stays refused until the graph is at
/// NULL, then the same engine takes the next stream and hands preview back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_past_the_eos_cutoff_admits_start_once_the_encoder_lets_go() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), false).await;
    let (rearmed, preview) = mpsc::channel();
    engine.preview_leg.set_idle_builder(Box::new(move |_| {
        let _observer = rearmed.send(());
        crate::engine::IdleBuildOutcome::Failed(crate::engine::PreviewSourceFailure::DeviceBusy)
    }));
    engine.preview_leg_control().activate(Some("camera"));
    let encoder = stall_encoder(&engine).await;
    let (closing, (at_null, allow_null)) = seam();
    *pipeline.imp().closing.lock() = Some(closing);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "operator");
    assert_view(&end, "stopping", Some(&id), false);
    assert_eq!(operator.next().await["result"]["outcome"], "quarantined");
    assert_start_fenced(&mut operator).await;
    assert!(at_null.try_recv().is_err(), "NULL raced the held encoder");
    while preview.try_recv().is_ok() {}

    encoder.send(()).unwrap();
    reached(at_null).await;
    // The encoder let go, but its graph still owns the devices.
    assert_start_fenced(&mut operator).await;
    assert!(!engine.watchdog_healthy());
    assert!(
        preview.try_recv().is_err(),
        "preview reopened a held camera"
    );
    allow_null.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "operator");
    assert_eq!(pipeline.current_state(), gst::State::Null);
    assert!(preview.try_recv().is_ok(), "preview was never handed back");
    assert_next_stream(&engine, &server, &mut operator).await;
}

/// An Apply retires its old graph before anything asks for the handback, and
/// goes terminal on the held encoder. The late release still owes both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_past_the_eos_cutoff_admits_start_once_the_encoder_lets_go() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (session, _eos) = playing_session(pipeline.upcast_ref(), false).await;
    let held = parking_lot::Mutex::new(Some(session));
    engine.set_test_session_factory(Arc::new(move || {
        let held = held.lock().take();
        Ok(held.unwrap_or_else(|| Session::fake(Arc::new(Counting::default()))))
    }));
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let encoder = stall_encoder(&engine).await;
    let (mut observer, _) = observe(&server).await;
    let change = operator
        .call("change-config", json!({"resolution": "1280x720"}))
        .await;
    assert_eq!(change["result"]["reason"], "teardown_timeout", "{change}");
    // No Stop is owed this end, so the run loop's tick publishes it.
    engine.session_retirement_tick();
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "engine");
    assert_start_fenced(&mut operator).await;

    encoder.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "engine");
    assert_next_stream(&engine, &server, &mut operator).await;
}

/// The encoder letting go is not the proof; the graph reaching NULL is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_encoder_whose_graph_refuses_null_keeps_start_fenced() {
    let (engine, _, server) = setup();
    let pipeline = gst::Pipeline::new();
    let element = refusing(false);
    pipeline.add(&element).unwrap();
    let (id, _) = install_playing(&engine, &pipeline, false).await;
    let encoder = stall_encoder(&engine).await;
    let mut operator = Peer::connect(&server).await;
    let stop = operator
        .call("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "quarantined", "{stop}");

    encoder.send(()).unwrap();
    assert_release_refused(&engine, &server, &mut operator, &id).await;
    element.imp().refuse.store(false, Ordering::Release);
}

/// The release limit follows the same rule as the EOS cutoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_past_the_release_limit_admits_start_once_null_returns() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), false).await;
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    let (closing, (at_null, allow_null)) = seam();
    *pipeline.imp().closing.lock() = Some(closing);
    let (mut observer, _) = observe(&server).await;
    let mut operator = Peer::connect(&server).await;
    operator
        .send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(at_null).await;
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "operator");
    assert_eq!(operator.next().await["result"]["outcome"], "quarantined");
    assert_start_fenced(&mut operator).await;

    allow_null.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "operator");
    assert_next_stream(&engine, &server, &mut operator).await;
}

const LOST: &str = "/dev/video41";

fn lost_camera() -> cerastream_core::sources::DiscoveredDevice {
    cerastream_core::sources::DiscoveredDevice::video("lost", LOST)
}

fn closing_camera() -> GatedPipeline {
    glib::Object::builder()
        .property("name", "capleg:/dev/video41:0")
        .build()
}

/// A detached close may outlive Stop and the next Start, but cannot change
/// the new session's preview or let the same camera open twice.
async fn a_camera_close_across_start(graph: bool) {
    let (engine, _, server) = setup();
    let id = if graph {
        let pipeline = gst::Pipeline::new();
        install_playing(&engine, &pipeline, false).await.0
    } else {
        install_stream(&engine, None)
    };
    let camera = closing_camera();
    let (closing, (at_null, allow_null)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    let mut operator = stop_past_a_closing_camera(&engine, &server, &id, &camera, at_null).await;

    let transports = counted(&engine);
    let next = start_legacy(&server, &mut operator).await;
    let transport = Arc::clone(&transports.lock()[0]);
    sends_through(&engine, &transport).await;
    assert!(engine.camera_held(&lost_camera()));
    assert!(engine.preview_leg.session_active());
    allow_null.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert_eq!(camera.current_state(), gst::State::Null);
    assert!(!engine.camera_held(&lost_camera()));
    assert!(engine.preview_leg.session_active());
    assert_view(&view(&server).await, "streaming", Some(&next), false);
    sends_through(&engine, &transport).await;
    let stop = operator
        .call("stop", json!({"attempt_id":next,"cause":"operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_camera_close_admits_start_after_the_graph_released() {
    a_camera_close_across_start(true).await;
}

/// The same rule holds between two graphs of one stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_camera_close_admits_start_with_no_graph_to_release() {
    a_camera_close_across_start(false).await;
}

/// Returning late is not the proof here either: the camera refused its close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_camera_close_that_is_refused_keeps_only_that_camera_fenced() {
    let (engine, _, server) = setup();
    let id = install_stream(&engine, None);
    let camera: RefusesNull = glib::Object::builder()
        .property("name", "capleg:/dev/video41:0")
        .build();
    camera.imp().refuse.store(true, Ordering::Release);
    let (closing, (at_null, allow_null)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    let mut operator = stop_past_a_closing_camera(&engine, &server, &id, &camera, at_null).await;

    allow_null.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(engine.camera_held(&lost_camera()));
    assert_next_stream(&engine, &server, &mut operator).await;
    assert!(engine.camera_held(&lost_camera()));
    camera.imp().refuse.store(false, Ordering::Release);
    engine.capture_rebind_tick();
    assert!(!engine.camera_held(&lost_camera()));
    assert_eq!(camera.current_state(), gst::State::Null);
}

/// An Apply asks for the handback only after the limit has passed, and the limit
/// passes just after the graph's release was recorded. Preview is still
/// suspended until handback, but a detached camera does not hold it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handback_asked_for_past_the_limit_rearms_preview_before_the_camera_closes() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let camera = closing_camera();
    let (closing, (at_null, allow_null)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera), "the close is held");
    reached(at_null).await;
    let (recorded, store) = arm(&engine.runner.seams.release_recorded);
    let (handing_back, hand_back) = arm(&engine.runner.seams.handback);
    let (mut observer, _) = observe(&server).await;
    operator
        .send("change-config", json!({"resolution": "1280x720"}))
        .await;
    reached(recorded).await;
    engine.expire_matched_slot(&mut engine.inner.lock());
    let change = operator.next().await;
    assert_eq!(change["result"]["reason"], "teardown_timeout", "{change}");
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "quarantined", "engine");
    assert_start_fenced(&mut operator).await;

    store.send(()).unwrap();
    reached(handing_back).await;
    assert_start_fenced(&mut operator).await;
    assert_ne!(camera.current_state(), gst::State::Null);
    assert!(engine.preview_leg.session_active());
    hand_back.send(()).unwrap();
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_view(&vacant, "idle", None, true);
    assert_end(&vacant, &id, "quarantined", "engine");
    assert!(engine.camera_held(&lost_camera()));
    assert!(!engine.preview_leg.session_active());
    assert_next_stream(&engine, &server, &mut operator).await;
    allow_null.send(()).unwrap();
    engine.kept_capture.workers_finished();
    assert_eq!(camera.current_state(), gst::State::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_quarantine_closes_media_before_the_end_is_observable() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), true).await;
    let media = engine.inner.lock().session.as_ref().unwrap().egress.clone();
    let (gate, (entered, release)) = seam();
    let (returned, done) = mpsc::channel();
    *pipeline.imp().send.lock() = Some((gate, returned));
    let (mut observer, _) = observe(&server).await;
    let mut peer = Peer::connect(&server).await;
    peer.send("stop", json!({"attempt_id": id, "cause": "client"}))
        .await;
    reached(entered).await;
    assert!(
        !media.sends_closed.load(Ordering::Acquire),
        "an orderly client Stop may still drain its tail"
    );
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == id).await;
    let closed_at_end = media.sends_closed.load(Ordering::Acquire);
    release.send(()).unwrap();
    done.recv_timeout(BOUND).unwrap();
    pipeline.set_state(gst::State::Null).unwrap();
    assert_end(&end, &id, "quarantined", "client");
    assert!(closed_at_end, "a quarantined session still admits sends");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_without_a_prior_stop_quarantines_a_blocked_legacy_eos() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), true).await;
    let (gate, (entered, release)) = seam();
    let (returned, done) = mpsc::channel();
    *pipeline.imp().send.lock() = Some((gate, returned));
    let (mut observer, _) = observe(&server).await;
    let shutdown = tokio::spawn(async move { engine.shutdown().await });
    reached(entered).await;
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    release.send(()).unwrap();
    done.recv_timeout(BOUND).unwrap();
    timeout(BOUND, shutdown).await.unwrap().unwrap();
    pipeline.set_state(gst::State::Null).unwrap();
    assert_end(
        &end.expect("legacy shutdown never published its end"),
        &id,
        "quarantined",
        "engine",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_quarantines_if_program_null_does_not_return() {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, _) = install_playing(&engine, pipeline.upcast_ref(), false).await;
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    let (closing, (entered, release)) = seam();
    *pipeline.imp().closing.lock() = Some(closing);
    let (mut observer, _) = observe(&server).await;
    let mut peer = Peer::connect(&server).await;
    peer.send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(entered).await;
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    drop(release);
    pipeline.set_state(gst::State::Null).unwrap();
    assert_end(
        &end.expect("blocked NULL held the end"),
        &id,
        "quarantined",
        "operator",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_quarantines_if_capture_and_preview_handback_never_acknowledges() {
    let (engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut peer).await;
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    let (entered, release) = arm(&engine.runner.seams.handback);
    let (mut observer, _) = observe(&server).await;
    peer.send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(entered).await;
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    release.send(()).unwrap();
    assert_end(
        &end.expect("blocked handback held the end"),
        &id,
        "quarantined",
        "operator",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_stop_publishes_quarantine_while_preview_rearm_is_held() {
    let (engine, _, server) = setup();
    let mut peer = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut peer).await;
    let (mut observer, _) = observe(&server).await;
    let (gate, (entered, release)) = seam();
    let gate = parking_lot::Mutex::new(Some(gate));
    engine.preview_leg.set_idle_builder(Box::new(move |_| {
        let blocked = gate.lock().take();
        if let Some((entered, release)) = blocked {
            entered.send(()).unwrap();
            let _released = release.recv();
        }
        crate::engine::IdleBuildOutcome::Failed(crate::engine::PreviewSourceFailure::DeviceBusy)
    }));
    engine.preview_leg_control().activate(Some("camera"));
    budget(&engine, 0);
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    peer.send("stop", Value::Null).await;
    reached(entered).await;
    assert!(
        peer.next().await.get("error").is_some(),
        "unverified release"
    );
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    drop(release);
    let end = end.expect("ordinary Stop did not publish while preview rearm held");
    assert_end(&end, &id, "quarantined", "client");
    assert_view(&end, "stopping", Some(&id), false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targeted_stop_publishes_quarantine_while_lifecycle_is_held() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let (mut observer, _) = observe(&server).await;
    budget(&engine, 50);
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    // The release that follows is held, so the fence below never races it.
    let (handing_back, release) = arm(&engine.runner.seams.handback);
    let lifecycle = engine.lifecycle.lock().await;
    let mut stopper = stop_accepted(&server, &mut observer, &id).await;
    assert_eq!(stopper.next().await["result"]["outcome"], "retiring");
    let end = timeout(
        Duration::from_secs(3),
        until(&mut observer, |f| f["last_end"]["stream_id"] == id),
    )
    .await;
    drop(lifecycle);
    let end = end.expect("accepted Stop did not publish with lifecycle held");
    assert_end(&end, &id, "quarantined", "operator");
    assert_view(&end, "stopping", Some(&id), false);
    assert_start_fenced(&mut operator).await;
    reached(handing_back).await;
    release.send(()).unwrap();
}

async fn check_release(withhold_eos: bool, disconnect: bool) {
    let (engine, _, server) = setup();
    let pipeline: GatedPipeline = glib::Object::new();
    let (id, eos) = install_playing(&engine, pipeline.upcast_ref(), withhold_eos).await;
    let (mut observer, _) = observe(&server).await;
    let (gate, (entered, release)) = seam();
    let (exited, send_done) = mpsc::channel();
    *pipeline.imp().send.lock() = Some((gate, exited));
    let mut stop = Peer::connect(&server).await;
    stop.send("stop", json!({"attempt_id": id, "cause": "operator"}))
        .await;
    reached(entered).await;
    let stop = if disconnect {
        drop(stop);
        None
    } else {
        Some(stop)
    };
    release.send(()).unwrap();
    assert!(
        tokio::task::spawn_blocking(move || send_done.recv_timeout(BOUND))
            .await
            .unwrap()
            .expect("EOS dispatch returned"),
        "the pipeline refused the EOS event"
    );

    let end = until(&mut observer, |frame| frame["last_end"]["stream_id"] == id).await;
    assert_end(&end, &id, "released", "operator");
    assert_view(&end, "idle", None, true);
    assert_eq!(pipeline.current_state(), gst::State::Null);
    if let Some(mut stop) = stop {
        assert_eq!(stop.next().await["result"]["outcome"], "released");
    }
    if withhold_eos {
        assert!(
            eos.try_recv().is_err(),
            "the sink unexpectedly received EOS"
        );
    } else {
        let state = eos.try_recv().expect("EOS reached the sink before release");
        assert_eq!(state, gst::State::Playing, "EOS must precede NULL");
    }
}

/// Park the streaming thread in the next picture it hands the program sink, as a
/// stalled encoder does. The source keeps its stream lock until the sender fires.
async fn stall_encoder(engine: &Engine) -> mpsc::Sender<()> {
    let sink = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .program_sink
        .clone();
    let (hold, (entered, release)) = seam();
    let hold = parking_lot::Mutex::new(Some(hold));
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let stalled = hold.lock().take();
            if let Some((entered, release)) = stalled {
                entered.send(()).unwrap();
                let _released = release.recv();
            }
            gst::PadProbeReturn::Ok
        })
        .expect("install the encoder stall");
    reached(entered).await;
    release
}

/// Only the device is held. An accidental wait in the handback must trip the
/// slot's short limit before the fixture lets the camera go.
async fn stop_past_a_closing_camera(
    engine: &Engine,
    server: &Server,
    id: &Value,
    camera: &impl IsA<gst::Element>,
    at_null: mpsc::Receiver<()>,
) -> Peer {
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(camera), "the close is held");
    reached(at_null).await;
    let (mut observer, _) = observe(server).await;
    let (parked, go) = arm(&engine.runner.seams.pass_start);
    let mut operator = stop_accepted(server, &mut observer, id).await;
    reached(parked).await;
    *engine.runner.seams.retirement_limit.lock() = Some(Duration::from_secs(1));
    go.send(()).unwrap();
    let end = until(&mut observer, |f| f["last_end"]["stream_id"] == *id).await;
    assert_end(&end, id, "released", "operator");
    assert_view(&end, "idle", None, true);
    assert_eq!(operator.next().await["result"]["outcome"], "released");
    assert!(engine.camera_held(&lost_camera()));
    assert!(engine.watchdog_healthy());
    operator
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_waits_for_a_mixer_cleanup_job_but_not_a_dropped_camera() {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let id = start_legacy(&server, &mut operator).await;
    let camera = closing_camera();
    let (closing, (entered, release)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera));
    reached(entered).await;
    // Rebind::run holds this permit even before the old capture has
    // parked its tee and registered any failed closes.
    let cleanup = engine.kept_capture.hold_job();
    budget(&engine, 0);
    let (mut observer, _) = observe(&server).await;
    let mut stop = stop_accepted(&server, &mut observer, &id).await;
    assert_eq!(stop.next().await["result"]["outcome"], "retiring");
    let late = gst::ElementFactory::make("fakesrc").build().unwrap();
    late.set_state(gst::State::Ready).unwrap();
    engine.kept_capture.retain(&late);
    assert_view(&view(&server).await, "stopping", Some(&id), false);
    drop(cleanup);
    let idle = timeout(BOUND, until(&mut observer, |frame| frame["vacant"] == true))
        .await
        .expect("mixer finished but the unrelated camera held Idle");
    assert_end(&idle, &id, "released", "operator");
    assert_eq!(late.current_state(), gst::State::Null);
    assert!(engine.camera_held(&lost_camera()));
    release.send(()).unwrap();
    engine.kept_capture.workers_finished();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_detects_a_detached_close_even_without_a_retiring_slot() {
    for streaming in [false, true] {
        let (engine, _, server) = setup();
        if streaming {
            let mut operator = Peer::connect(&server).await;
            start_legacy(&server, &mut operator).await;
        }
        let camera = closing_camera();
        let (closing, (entered, release)) = seam();
        *camera.imp().closing.lock() = Some(closing);
        camera.set_state(gst::State::Ready).unwrap();
        assert!(!engine.kept_capture.close(&camera));
        reached(entered).await;
        timeout(BOUND, engine.shutdown())
            .await
            .expect("shutdown joined the camera");
        assert!(
            engine.retirement_failed(),
            "must exit without running native destructors"
        );
        release.send(()).unwrap();
        engine.kept_capture.workers_finished();
        assert_eq!(camera.current_state(), gst::State::Null);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_camera_only_withholds_while_idle_and_recovers_on_release() {
    let (engine, _, server) = setup();
    let camera = closing_camera();
    let (closing, (entered, release)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera));
    reached(entered).await;
    assert!(engine.watchdog_healthy());
    let overdue = engine.now_ms() + 15_001;
    assert!(engine.watchdog_healthy_at(overdue));
    assert!(engine.watchdog_healthy_at(overdue + 59_999));
    assert!(!engine.watchdog_healthy_at(overdue + 60_000));
    let mut operator = Peer::connect(&server).await;
    let refused = operator
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("device release"),
        "{refused}"
    );
    release.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(engine.watchdog_healthy_at(overdue + 60_001));
    engine.watchdog_sent();
    assert_next_stream(&engine, &server, &mut operator).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_already_accepted_keeps_pinging_despite_an_overdue_camera() {
    let (engine, _, server) = setup();
    let camera = closing_camera();
    let (closing, (entered, release)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera));
    reached(entered).await;
    let mut operator = Peer::connect(&server).await;
    let (at, commit) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((at, held));
    let id = operator.prepare().await;
    operator.send("start", start_with(&id)).await;
    timeout(BOUND, commit).await.unwrap().unwrap();
    let overdue = engine.now_ms() + 15_001;
    assert!(engine.watchdog_healthy_at(overdue));
    resume.send(()).unwrap();
    assert_eq!(operator.next().await["result"]["attempt_id"], id);
    assert!(engine.watchdog_healthy());
    let reply = operator
        .call("stop", json!({"attempt_id":id,"cause":"operator"}))
        .await;
    assert_eq!(reply["result"]["outcome"], "released", "{reply}");
    assert!(engine.watchdog_healthy_at(overdue));
    assert!(!engine.watchdog_healthy_at(overdue + 60_000));
    release.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(engine.watchdog_healthy_at(overdue + 60_001));
}

#[tokio::test]
async fn advancing_stream_pings_when_a_dropped_device_is_overdue() {
    let (engine, _, _) = setup();
    let camera = closing_camera();
    let (closing, (entered, release)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera));
    reached(entered).await;
    let now = engine.now_ms() + 15_001;
    let session = Session::fake(Arc::new(Counting::default()));
    session.egress.ring.push(&[0x47; 188], now);
    session.liveness.record(now);
    install_stream(&engine, Some(session));
    assert!(engine.watchdog_healthy_at(now));
    engine.stop(None).await.unwrap();
    assert!(engine.watchdog_healthy_at(now));
    assert!(!engine.watchdog_healthy_at(now + 60_000));
    release.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(engine.watchdog_healthy_at(now + 60_001));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_restart_after_an_old_close_gets_a_fresh_idle_minute() {
    for scoped in [false, true] {
        restart_with_an_old_close(scoped).await;
    }
}

async fn restart_with_an_old_close(scoped: bool) {
    let (engine, _, server) = setup();
    let mut operator = Peer::connect(&server).await;
    let first = start_legacy(&server, &mut operator).await;
    let camera = closing_camera();
    let (closing, (entered, release)) = seam();
    *camera.imp().closing.lock() = Some(closing);
    camera.set_state(gst::State::Ready).unwrap();
    assert!(!engine.kept_capture.close(&camera));
    reached(entered).await;
    let now = engine.now_ms() + 26_000;
    let stop = operator
        .call("stop", json!({"attempt_id":first,"cause":"operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    assert!(engine.watchdog_healthy_at(now));
    let transports = counted(&engine);
    let next = if scoped {
        start_scoped(&mut operator).await
    } else {
        start_legacy(&server, &mut operator).await
    };
    let transport = Arc::clone(&transports.lock()[0]);
    sends_through(&engine, &transport).await;
    assert!(engine.camera_held(&lost_camera()));
    let stop = operator
        .call("stop", json!({"attempt_id":next,"cause":"operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
    // No tick during the short stream: admission itself must reset the timer.
    assert!(engine.watchdog_healthy_at(now + 60_000));
    assert!(engine.watchdog_healthy_at(now + 119_999));
    assert!(!engine.watchdog_healthy_at(now + 120_000));
    release.send(()).unwrap();
    engine.kept_capture.workers_finished();
    engine.capture_rebind_tick();
    assert!(engine.watchdog_healthy_at(now + 120_001));
}

/// The overdue work reported a failed release: the fence never lifts.
pub(super) async fn assert_release_refused(
    engine: &Engine,
    server: &Server,
    operator: &mut Peer,
    id: &Value,
) {
    timeout(BOUND, async {
        loop {
            let changed = engine.runner.changed.notified();
            let settled = engine
                .inner
                .lock()
                .retiring
                .as_ref()
                .expect("an unverified release keeps its slot")
                .tasks_finished();
            if settled {
                return;
            }
            changed.await;
        }
    })
    .await
    .expect("the overdue work reported its refused NULL");
    engine.session_retirement_tick();
    assert_start_fenced(operator).await;
    assert_view(&view(server).await, "stopping", Some(id), false);
    assert!(!engine.watchdog_healthy());
}

/// The released engine is healthy, stops as idle, and streams again.
pub(super) async fn assert_next_stream(engine: &Engine, server: &Server, operator: &mut Peer) {
    assert!(engine.watchdog_healthy());
    assert_eq!(
        operator.call("stop", Value::Null).await["result"],
        json!({"state": "idle"})
    );
    let next = start_legacy(server, operator).await;
    let stop = operator
        .call("stop", json!({"attempt_id": next, "cause": "operator"}))
        .await;
    assert_eq!(stop["result"]["outcome"], "released", "{stop}");
}

pub(super) async fn install_playing(
    engine: &Engine,
    pipeline: &gst::Pipeline,
    withhold_eos: bool,
) -> (Value, mpsc::Receiver<gst::State>) {
    let (session, observed) = playing_session(pipeline, withhold_eos).await;
    (install_stream(engine, Some(session)), observed)
}

/// A committed legacy stream; with no `session` it is between two graphs.
pub(super) fn install_stream(engine: &Engine, session: Option<Session>) -> Value {
    let mut owner = crate::engine::start_attempt::LegacyStream::new().unwrap();
    owner.mark_committed();
    let id = json!(owner.id);
    let mut inner = engine.inner.lock();
    inner.state = cerastream_ipc::messages::StreamState::Streaming;
    inner.legacy_stream = Some(owner);
    inner.session = session;
    id
}

async fn playing_session(
    pipeline: &gst::Pipeline,
    withhold_eos: bool,
) -> (Session, mpsc::Receiver<gst::State>) {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let sink = gst_app::AppSink::builder().sync(false).build();
    pipeline.add_many([&src, sink.upcast_ref()]).unwrap();
    src.link(&sink).unwrap();
    if withhold_eos {
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
                if info
                    .event()
                    .is_some_and(|event| event.type_() == gst::EventType::Eos)
                {
                    gst::PadProbeReturn::Drop
                } else {
                    gst::PadProbeReturn::Ok
                }
            })
            .expect("install EOS hold");
    }
    let (flowing, sample) = oneshot::channel();
    let (eos, observed) = mpsc::channel();
    let mut flowing = Some(flowing);
    let weak = pipeline.downgrade();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(flowing) = flowing.take() {
                    let _observer = flowing.send(());
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .eos(move |_| {
                if let Some(pipeline) = weak.upgrade() {
                    let _observer = eos.send(pipeline.current_state());
                }
            })
            .build(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    timeout(BOUND, sample).await.expect("first sample").unwrap();
    assert!(!sink.is_eos(), "the program must still be flowing");
    let mut session = Session::fake(Arc::new(Counting::default()));
    session.pipeline = pipeline.clone();
    session.program_sink = sink.upcast();
    (session, observed)
}
