//! A refused size never connects. The next connect belongs to rollback.
use super::change_presence::{discovery_lists, run_queued};
use super::number_taken::{on_air, same_serial};
use super::*;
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
