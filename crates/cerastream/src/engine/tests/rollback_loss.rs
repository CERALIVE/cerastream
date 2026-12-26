//! A refused size never connects. The next connect belongs to rollback.
use super::change_presence::{discovery_lists, run_queued};
use super::number_taken::{on_air, open_cameras, same_serial};
use super::*;
use crate::engine::SessionMode;
use cerastream_ipc::messages::ConfigChangePhase;

async fn stream(fixture: &Fixture, passthrough: Option<&str>) -> Arc<Engine> {
    let a = bench(fixture.root());
    plug("7-1", "7", "3", SERIAL, false);
    let c = same_serial(C, "7-1");
    let engine = Arc::new(engine_with(fixture, vec![a, c.clone()]));
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    engine.start(params.clone()).await.unwrap();
    engine.force_known_good(params);
    discovery_lists(&engine, vec![c]);
    engine
}

async fn undo(engine: &Engine) {
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{reply:?}"
    );
    assert_eq!(on_air(engine).1, "7-1");
    assert_eq!(waiting(engine).0, [A]);
    let inner = engine.inner.lock();
    assert!(inner.session.as_ref().unwrap().switch.is_some());
}

fn at_open(engine: &Arc<Engine>, loss: fn()) {
    let engine = Arc::clone(engine);
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        assert!(engine.inner.lock().rebuild.restoring);
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.on_ready = Some((bus.ready, Box::new(loss)));
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_drops_as_the_replacement_opens_it() {
    if !in_own_process(module_path!(), "backup_drops_as_the_replacement_opens_it") {
        return;
    }
    for mode in [Some("on"), None] {
        for spare in [true, false] {
            successive_losses(mode, spare).await;
        }
    }
}

async fn successive_losses(mode: Option<&str>, spare: bool) {
    let fixture = Fixture::new();
    let engine = stream(&fixture, mode).await;
    if spare {
        let other = plug("8-1", "8", "6", "K1L2M3N4O5", false);
        discovery_lists(
            &engine,
            vec![
                same_serial(C, "7-1"),
                discovered("/dev/video6", "8-1", &other),
            ],
        );
    }
    let observer = Arc::clone(&engine);
    let (sent, mut seen) = tokio::sync::oneshot::channel();
    let (connected, mut final_deadline) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        let until = observer.inner.lock().rebuild.rollback_until.unwrap();
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.on_ready = Some((bus.ready, Box::new(unplug_a)));
        bus.on_connect = Some(Box::new(move || {
            assert_eq!(observer.inner.lock().rebuild.rollback_until, Some(until));
            // Synchronous READY barrier: no camera can open until this returns.
            let mut bus = BUS.lock();
            let bus = bus.as_mut().unwrap();
            bus.on_ready = Some((
                bus.ready,
                Box::new(move || {
                    unplug_c();
                    sent.send(until).unwrap();
                }),
            ));
            bus.on_connect = Some(Box::new(move || {
                let deadline = observer.inner.lock().rebuild.rollback_until;
                connected.send(deadline).unwrap();
            }));
        }));
    }));
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    let until = seen.try_recv().expect("replacement reached READY");
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{mode:?} spare={spare}: {reply:?}"
    );
    assert!(Instant::now() < until);
    assert_eq!(final_deadline.try_recv().unwrap(), Some(until));
    if spare {
        assert_eq!(on_air(&engine).1, "8-1");
    } else {
        assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    }
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .switch
        .is_some());
    assert!(waiting(&engine).0.contains(&A.to_string()));
    assert!(waiting(&engine).0.contains(&C.to_string()));
    if mode.is_some() {
        plug("5-1", "5", "8", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video5", "5-1")]);
        lost_together::settle(&engine);
        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        run_queued(&engine).await;
        assert_eq!(on_air(&engine).1, "5-1");
        assert!(engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .passthrough_camera
            .is_some());
    }
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_drops_when_the_pick_was_already_gone_at_build() {
    if !in_own_process(
        module_path!(),
        "backup_drops_when_the_pick_was_already_gone_at_build",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, Some("on")).await;
    unplug_a();
    at_open(&engine, unplug_c);
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert!(BUS.lock().as_ref().unwrap().on_ready.is_none());
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{reply:?}"
    );
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_drops_before_or_after_the_replacement_open() {
    if !in_own_process(
        module_path!(),
        "backup_drops_before_or_after_the_replacement_open",
    ) {
        return;
    }
    for playing in [false, true] {
        let fixture = Fixture::new();
        let engine = stream(&fixture, Some("on")).await;
        let (entered, at_commit) = tokio::sync::oneshot::channel();
        let (resume, held) = tokio::sync::oneshot::channel();
        BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
            unplug_a();
            if !playing {
                BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(unplug_c));
            }
        }));
        if playing {
            *engine.start_commit_barrier.lock() = Some((entered, held));
        }
        let loss = async {
            if playing {
                at_commit.await.unwrap();
                assert_eq!(opened_ports().last(), Some(&Some("7-1")));
                let camera = BUS.lock().as_ref().unwrap().last_open.upgrade().unwrap();
                unplug_c();
                gst::element_error!(camera, gst::ResourceError::Read, ("backup unplugged"));
                resume.send(()).unwrap();
            }
        };
        let change = serde_json::json!({ "resolution": "3840x2160" });
        let undo = engine.change_config(serde_json::from_value(change).unwrap());
        let (reply, ()) = tokio::join!(undo, loss);
        let reply = reply.unwrap();
        assert_eq!(
            (reply.phase, reply.state),
            (ConfigChangePhase::Reverted, StreamState::Streaming),
            "{playing:?}: {reply:?}"
        );
        assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_rollback_loses_its_camera_at_open() {
    if !in_own_process(module_path!(), "encoded_rollback_loses_its_camera_at_open") {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, None).await;
    at_open(&engine, unplug_a);
    undo(&engine).await;
    engine.stop(None).await.unwrap();
}

/// A V4L2 camera opens before the switch selects it, so it can also fail before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_loses_a_camera_that_opens_before_it_is_selected() {
    if !in_own_process(
        module_path!(),
        "rollback_loses_a_camera_that_opens_before_it_is_selected",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, None).await;
    BUS.lock().as_mut().unwrap().opens_in_ready = true;
    at_open(&engine, unplug_a);
    undo(&engine).await;
    engine.stop(None).await.unwrap();
}

/// A refused change is undone to a layout whose second camera C is gone, so its main camera A is opened alone,
/// and drops at that moment. The stream goes on without both of them, black or with a third camera. C goes on
/// air when it is back, and the layout is asked for once A is back too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_loses_both_cameras_of_a_layout_in_turn() {
    if !in_own_process(
        module_path!(),
        "rollback_loses_both_cameras_of_a_layout_in_turn",
    ) {
        return;
    }
    for (opens_in_ready, third) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("opens in READY: {opens_in_ready}, third camera: {third}");
        let fixture = Fixture::new();
        let engine = layout_without_its_second_camera(&fixture, third).await;
        BUS.lock().as_mut().unwrap().opens_in_ready = opens_in_ready;
        at_open(&engine, unplug_a);
        back_to_the_layout(&engine).await;
        assert!(BUS.lock().as_ref().unwrap().on_ready.is_none(), "{case}");
        if third {
            assert_eq!(on_air(&engine).1, "8-1", "{case}");
        } else {
            let active = active_input(&engine);
            assert_eq!(active.as_deref(), Some(STANDBY_LEG_ID), "{case}");
        }

        plug("7-1", "7", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(C, "7-1")]);
        lost_together::settle(&engine);
        assert_eq!(on_air(&engine).1, "7-1", "{case}");
        plug("5-1", "5", "8", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(A, "5-1")]);
        lost_together::settle(&engine);
        asks_for_layout(&engine);
        engine.stop(None).await.unwrap();
    }
}

/// The main camera A of the layout is unplugged too, but nobody noticed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_without_either_camera_of_a_layout_waits_for_the_second() {
    if !in_own_process(
        module_path!(),
        "rollback_without_either_camera_of_a_layout_waits_for_the_second",
    ) {
        return;
    }
    the_second_camera_takes_over(unplug_a, false).await;
}

/// The main camera A of the layout hangs. It gives no picture, but it is still on its port and listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_with_a_hung_main_camera_waits_for_the_second() {
    if !in_own_process(
        module_path!(),
        "rollback_with_a_hung_main_camera_waits_for_the_second",
    ) {
        return;
    }
    the_second_camera_takes_over(a_leaves_the_bus, true).await;
}

/// The second camera C of a layout is away, and the main one is gone after `loss`. A refused change is undone,
/// and a third camera is on air. C goes on air once it is back, also if discovery still lists the main one.
async fn the_second_camera_takes_over(loss: fn(), main_is_listed: bool) {
    let fixture = Fixture::new();
    let engine = layout_without_its_second_camera(&fixture, true).await;
    loss();
    back_to_the_layout(&engine).await;
    assert_eq!(on_air(&engine).1, "8-1", "the third camera covers for both");
    plug("7-1", "7", "9", SERIAL, false);
    let mut rows = vec![same_serial(C, "7-1")];
    if main_is_listed {
        rows.push(same_serial(A, "5-1"));
    }
    discovery_lists(&engine, rows);
    lost_together::settle(&engine);
    let open = open_cameras(&engine);
    let second = (C.to_string(), Some("usb:7-1".to_string()));
    assert!(
        open.contains(&second),
        "the second camera is back: {open:?}"
    );
    assert_eq!(on_air(&engine).1, "7-1", "the third camera stays on air");
    engine.stop(None).await.unwrap();
}

/// The proven settings are a layout of A and C. C is unplugged, and A is on air alone, with or without a
/// `third` camera as its backup.
async fn layout_without_its_second_camera(fixture: &Fixture, third: bool) -> Arc<Engine> {
    use crate::engine::composition::READY_TRIAL_SPEC;
    use cerastream_core::graph::spec::ElementSpec;

    let engine = stream(fixture, None).await;
    // This host has no compositor. The layout is only validated: without C it is never built.
    READY_TRIAL_SPEC
        .lock()
        .push((Arc::as_ptr(&engine) as usize, ElementSpec::new("identity")));
    store_layout(&engine, A, C);
    let layout = engine.inner.lock().intent.intended.clone().unwrap();
    engine.force_known_good(layout);
    unplug_c();
    number_taken::stops_sending(&engine, C);
    let mut listed = Vec::new();
    if third {
        // Not a twin of C, or it would be taken for C, plugged in elsewhere.
        let interface = plug("8-1", "8", "4", "THIRD", false);
        listed.push(discovered("/dev/video7", "8-1", &interface));
    }
    discovery_lists(&engine, listed);
    lost_together::settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1");
    engine
}

/// A change that no camera can do is undone, and the stream goes on.
async fn back_to_the_layout(engine: &Engine) {
    // This host cannot run the layout, so A is on air alone. An undo only goes back to the layout if that
    // is what the stream runs. Otherwise it goes back to the camera on air.
    engine.inner.lock().session.as_mut().unwrap().mode = SessionMode::Composition;
    let change = serde_json::json!({ "composition": null, "resolution": "3840x2160" });
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{reply:?}"
    );
}

/// Both cameras of the layout have been back long enough, and the stream asks for it again.
fn asks_for_layout(engine: &Engine) {
    {
        let mut inner = engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        for back in ctx.committed_at.values_mut() {
            *back = back.checked_sub(Duration::from_secs(60)).unwrap();
        }
    }
    engine.composition_suspend_tick();
    let inner = engine.inner.lock();
    let request = inner.intent.pending.as_ref().expect("the layout resumes");
    assert_eq!(request.kind, TransitionKind::Resume);
    let layout = &request.projection;
    assert_eq!(layout.input_id.as_deref(), Some(A));
    assert_eq!(layout.composition.as_ref().unwrap().secondary_input_id, C);
}

/// A layout waits for its main camera A, and C is on air alone. C drops as a refused change is undone, so the
/// rollback starts twice. The layout is still waited for, and asked for once both cameras are back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_loses_the_camera_that_stands_in_for_a_layout() {
    use crate::engine::intent::Suspension;
    use cerastream_ipc::events::SuspensionKind::CompositionPrimaryAbsent;

    if !in_own_process(
        module_path!(),
        "rollback_loses_the_camera_that_stands_in_for_a_layout",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, None).await;
    unplug_a();
    number_taken::stops_sending(&engine, A);
    lost_together::settle(&engine);
    assert_eq!(on_air(&engine).1, "7-1");
    store_layout(&engine, A, C);
    engine.inner.lock().intent.suspension = Some(Suspension {
        kind: TransitionKind::Suspend,
        suspension_kind: CompositionPrimaryAbsent,
        since_ms: 1,
    });
    let change = |delta| {
        let engine = Arc::clone(&engine);
        async move {
            let delta = serde_json::from_value(delta).unwrap();
            let reply = engine.change_config(delta).await.unwrap();
            assert_eq!(reply.state, StreamState::Streaming, "{reply:?}");
            reply.phase
        }
    };
    let encoder = change(serde_json::json!({ "pipeline": "auto" })).await;
    assert_eq!(encoder, ConfigChangePhase::Applied);
    at_open(&engine, unplug_c);
    let size = change(serde_json::json!({ "resolution": "3840x2160" })).await;
    assert_eq!(size, ConfigChangePhase::Reverted);
    assert!(BUS.lock().as_ref().unwrap().on_ready.is_none());
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));

    plug("5-1", "5", "8", SERIAL, false);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(A, "5-1"), same_serial(C, "7-1")]);
    lost_together::settle(&engine);
    asks_for_layout(&engine);
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_loses_a_camera_still_listed_by_the_kernel() {
    if !in_own_process(
        module_path!(),
        "rollback_loses_a_camera_still_listed_by_the_kernel",
    ) {
        return;
    }
    for mode in [Some("on"), None] {
        let fixture = Fixture::new();
        let engine = stream(&fixture, mode).await;
        at_open(&engine, a_leaves_the_bus);
        undo(&engine).await;
        assert!(root().join("sys/bus/usb/devices/5-1").exists());
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_rollback_loses_its_camera_after_playing() {
    if !in_own_process(
        module_path!(),
        "passthrough_rollback_loses_its_camera_after_playing",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, Some("on")).await;
    let (entered, at_commit) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.start_commit_barrier.lock() = Some((entered, held));
    let loss = async {
        at_commit.await.unwrap();
        assert!(engine.inner.lock().rebuild.restoring);
        let camera = BUS.lock().as_ref().unwrap().last_open.upgrade().unwrap();
        assert!(camera.name().starts_with("passthrough:"));
        unplug_a();
        gst::element_error!(camera, gst::ResourceError::Read, ("camera unplugged"));
        resume.send(()).unwrap();
    };
    tokio::join!(undo(&engine), loss);
    plug("5-1", "5", "8", SERIAL, false);
    discovery_lists(&engine, vec![same_serial("/dev/video5", "5-1")]);
    lost_together::settle(&engine);
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert_eq!(on_air(&engine).1, "5-1");
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .passthrough_camera
        .is_some());
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stand_in_spends_the_remainder_of_one_rollback() {
    if !in_own_process(
        module_path!(),
        "a_stand_in_spends_the_remainder_of_one_rollback",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, Some("on")).await;
    let observer = Arc::clone(&engine);
    let (sent, mut seen) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        let first = observer.inner.lock().rebuild.rollback_until.unwrap();
        assert!(first <= Instant::now() + Duration::from_secs(25));
        unplug_a();
        BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
            let inner = observer.inner.lock();
            let remaining = inner
                .rebuild
                .limit(Instant::now() + Duration::from_secs(25));
            sent.send((first, remaining)).unwrap();
        }));
    }));
    undo(&engine).await;
    let (first, second) = seen.try_recv().expect("both graphs connected");
    assert_eq!(first, second);
    assert!(engine.inner.lock().rebuild.rollback_until.is_none());
    engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_rollback_cannot_open_a_replacement() {
    if !in_own_process(
        module_path!(),
        "an_expired_rollback_cannot_open_a_replacement",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stream(&fixture, Some("on")).await;
    let observer = Arc::clone(&engine);
    let (sent, mut seen) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        unplug_a();
        let mut inner = observer.inner.lock();
        assert!(inner.rebuild.restoring);
        inner.rebuild.rollback_until = Some(Instant::now());
        sent.send(opened_ports()).unwrap();
    }));
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(opened_ports(), seen.try_recv().unwrap());
    engine
        .teardown_bounded(Duration::from_secs(5))
        .await
        .expect("the refused graph is released");
}
