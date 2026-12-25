use super::*;
use crate::engine::capture::hdmirx::node::SourceChanges;
use cerastream_ipc::messages::ConfigChangePhase;

pub(super) fn watch_change(
    session: &mut crate::engine::Session,
    id: &str,
    changed: bool,
) -> Arc<SourceChanges> {
    let watch = Arc::new(SourceChanges::Mock(AtomicBool::new(changed)));
    session
        .rebind
        .as_mut()
        .unwrap()
        .source_changes
        .insert(id.into(), watch.clone());
    watch
}

fn front() -> StartParams {
    let mut initial = params("none");
    initial.input_id = Some("front".into());
    initial
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    Change,
    Error,
    Eos,
}

// Rear is off screen. Third is ready, but front is still within its own
// startup opportunity. Observe every admitted picture and actual sent bytes.
async fn slow_front(rollback: bool, fault: Fault) {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["front", "rear", "third"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(front()).await.unwrap();
    record.confirm(&engine).await;
    record.reject.store(rollback, Ordering::SeqCst);
    let owner = Arc::downgrade(&engine);
    let opens = AtomicUsize::new(0);
    engine.set_test_session_factory(Arc::new(move || {
        let index = opens.fetch_add(1, Ordering::SeqCst);
        let mut next = front();
        if index == 0 {
            next.framerate = Some(25.0);
        }
        let mut session = owner.upgrade().unwrap().build_session(&next)?;
        if index == usize::from(rollback) {
            assert_eq!(session.active, "front");
            assert_eq!(session.legs[0].id, "front");
            watch_change(&mut session, "rear", matches!(fault, Fault::Change));
            let rear = session.legs.iter().find(|l| l.id == "rear").unwrap();
            let source = rear.elements[0].downgrade();
            let seen = AtomicUsize::new(0);
            session.legs[0]
                .elements
                .last()
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    if n == 2 && matches!(fault, Fault::Error) {
                        let camera = source.upgrade().unwrap();
                        gst::element_error!(camera, gst::StreamError::Failed, ("rear stopped"));
                    }
                    if n < 30 {
                        gst::PadProbeReturn::Drop
                    } else {
                        gst::PadProbeReturn::Remove
                    }
                })
                .unwrap();
        }
        Ok(session)
    }));
    let reply = outcomes::edit(&engine).await;
    let active = current(&engine).0;
    let degraded = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .degraded_inputs
        .clone();
    let proven = engine.known_good_confirmed().unwrap().input_id;
    let film = record.films.lock()[1 + usize::from(rollback)].clone();
    record.until(|| !film.bytes.lock().is_empty()).await;
    engine.stop(None).await.unwrap();
    let decoded = decoded_luma(&film.bytes.lock(), "mpegts");
    let raw = film.program.lock();
    assert_eq!(
        reply.phase,
        if rollback {
            ConfigChangePhase::Reverted
        } else {
            ConfigChangePhase::Applied
        }
    );
    assert!(
        !raw.is_empty()
            && raw.iter().all(|&y| y == 81)
            && decoded.iter().all(|&y| (60..=85).contains(&y)),
        "{fault:?}: {active} proven={proven:?} lost={degraded:?} raw={raw:?} decoded={decoded:?}"
    );
    assert_eq!(active, "front");
    assert_eq!(proven.as_deref(), Some("front"));
    assert_eq!(degraded, ["rear"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_hdmi_cannot_shorten_apply() {
    slow_front(false, Fault::Change).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_hdmi_cannot_shorten_rollback() {
    slow_front(true, Fault::Change).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_source_error_cannot_shorten_apply() {
    slow_front(false, Fault::Error).await;
}

async fn at_start_commit(fault: Fault, chosen: bool) {
    let fixture = Fixture::new();
    let (engine, record) = setup_cameras(&fixture, &["front", "rear"], false);
    *record.scene.lock() = Scene::Open;
    let owner = Arc::downgrade(&engine);
    let id = if chosen { "front" } else { "rear" };
    let (tx, rx) = std::sync::mpsc::channel();
    engine.set_test_session_factory(Arc::new(move || {
        let mut session = owner.upgrade().unwrap().build_session(&front())?;
        let watch = watch_change(&mut session, id, false);
        let leg = session.legs.iter().find(|l| l.id == id).unwrap();
        tx.send((watch, leg.elements.last().unwrap().clone()))
            .unwrap();
        Ok(session)
    }));
    let (at, proceed) = outcomes::pause(&engine);
    let worker = engine.clone();
    let start = tokio::spawn(async move { worker.start(front()).await });
    timeout(Duration::from_secs(5), at).await.unwrap().unwrap();
    let film = record.last();
    assert_eq!(film.program.lock().first(), Some(&81));
    let (watch, source) = rx.try_recv().unwrap();
    match fault {
        Fault::Change => {
            let SourceChanges::Mock(changed) = watch.as_ref() else {
                unreachable!()
            };
            changed.store(true, Ordering::SeqCst);
        }
        Fault::Error => gst::element_error!(source, gst::StreamError::Failed, ("camera stopped")),
        Fault::Eos => assert!(source
            .static_pad("src")
            .unwrap()
            .push_event(gst::event::Eos::new())),
    }
    proceed.send(()).unwrap();
    let result = start.await.unwrap();
    if chosen {
        assert!(result.is_err(), "{fault:?} on chosen camera: {result:?}");
        assert!(engine.inner.lock().session.is_none());
        assert!(film.bytes.lock().is_empty());
        return;
    }
    assert!(result.is_ok(), "{fault:?} on unused camera: {result:?}");
    record.confirm(&engine).await;
    assert_eq!(
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .degraded_inputs,
        ["rear"]
    );
    assert_eq!(
        engine.known_good_confirmed().unwrap().input_id.as_deref(),
        Some("front")
    );
    engine.stop(None).await.unwrap();
    assert!(film.program.lock().iter().all(|&y| y == 81));
    assert!(!film.bytes.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_selected_change_can_revoke_start() {
    for chosen in [true, false] {
        at_start_commit(Fault::Change, chosen).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_selected_camera_error_can_revoke_start() {
    for chosen in [true, false] {
        at_start_commit(Fault::Error, chosen).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_selected_eos_can_revoke_start() {
    for chosen in [true, false] {
        at_start_commit(Fault::Eos, chosen).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_change_does_not_block_the_first_rollback_proof() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["front", "rear"], false);
    *record.scene.lock() = Scene::Open;
    engine.start(front()).await.unwrap();
    record
        .until(|| record.last().mux_video.load(Ordering::SeqCst) >= 4)
        .await;
    assert!(engine.known_good_confirmed().is_none());
    watch_change(engine.inner.lock().session.as_mut().unwrap(), "rear", true);
    record.reject.store(true, Ordering::SeqCst);
    let result = engine
        .change_config(serde_json::from_value(json!({"framerate":25})).unwrap())
        .await;
    let good = engine.known_good_confirmed();
    let active = current(&engine).0;
    engine.stop(None).await.unwrap();
    assert_eq!(result.unwrap().phase, ConfigChangePhase::Reverted);
    assert_eq!(good.unwrap().input_id.as_deref(), Some("front"));
    assert_eq!(active, "front");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_change_vetoes_only_the_returning_camera_it_names() {
    for changed in ["rear", "third"] {
        let f = Fixture::new();
        let (engine, record) = setup_cameras(&f, &["front", "rear", "third"], false);
        *record.scene.lock() = Scene::Open;
        engine.start(front()).await.unwrap();
        record.confirm(&engine).await;
        *engine.device_registry_guard() =
            registry_with_devices(vec![camera("front"), camera("third")]);
        engine.capture_rebind_tick();
        let owner = Arc::downgrade(&engine);
        let build = engine.test_leg_realizer.lock().clone().unwrap();
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let leg = build(pipeline, switch, id, index)?;
            assert_eq!(id, "rear");
            let engine = owner.upgrade().unwrap();
            let sample = {
                let mut inner = engine.inner.lock();
                let session = inner.session.as_mut().unwrap();
                watch_change(session, changed, true);
                session.reserve_sources().unwrap()
            };
            sample.poll();
            Ok(leg)
        }));
        *engine.device_registry_guard() =
            registry_with_devices(vec![camera("front"), camera("rear"), camera("third")]);
        engine.settled_rebind_tick();
        let (returned, pending) = {
            let inner = engine.inner.lock();
            let s = inner.session.as_ref().unwrap();
            let pending = s.picture.graph.state.lock().changed.contains_key(changed);
            (s.leg_pad("rear").is_some(), pending)
        };
        engine.stop(None).await.unwrap();
        assert!(pending);
        assert_eq!(returned, changed != "rear", "watch on {changed}");
    }
}

// Losing an unused input cannot convert a genuinely silent rollback into
// a proved failover either. Keep sending while the selected open recovers.
async fn silent_rollback(spare: bool, hold_through_tick: bool) {
    let f = Fixture::new();
    let ids: &[&str] = if spare {
        &["front", "rear", "third"]
    } else {
        &["rear", "third"]
    };
    let (engine, record) = setup_cameras(&f, ids, false);
    *record.scene.lock() = Scene::Open;
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    let owner = Arc::downgrade(&engine);
    let candidate = AtomicBool::new(true);
    engine.set_test_session_factory(Arc::new(move || {
        let mut next = params("none");
        let trial = candidate.swap(false, Ordering::SeqCst);
        if trial {
            next.framerate = Some(25.0);
        }
        let mut session = owner.upgrade().unwrap().build_session(&next)?;
        if !trial {
            watch_change(&mut session, "third", true);
        }
        Ok(session)
    }));
    record.reject.store(true, Ordering::SeqCst);
    *record.scene.lock() = Scene::NoRear;
    let reply = outcomes::edit(&engine).await;
    let film = record.last();
    let sent = film.bytes.lock().len();
    record
        .until(|| film.bytes.lock().len() > sent && film.mux_video.load(Ordering::SeqCst) >= 8)
        .await;
    let active = current(&engine).0;
    let raw = film.program.lock().clone();
    let prefix = film.bytes.lock().clone();
    // Let exactly one returning buffer reach the old sink. Entry is not
    // completion: the streaming thread still owns the sink inside the probe.
    let old = film.source.lock().as_ref().unwrap().upgrade().unwrap();
    let src = old.static_pad("src").unwrap();
    let sink = src.peer().unwrap();
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let released = Arc::new(AtomicBool::new(false));
    let witness = released.clone();
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        notify.notify_one();
        witness.store(
            wait.lock().recv_timeout(Duration::from_secs(2)).is_ok(),
            Ordering::SeqCst,
        );
        gst::PadProbeReturn::Remove
    })
    .unwrap();
    *engine.device_registry_guard() = registry_with_devices(
        ids.iter()
            .copied()
            .filter(|&id| id != "third")
            .map(camera)
            .collect(),
    );
    *record.scene.lock() = Scene::Open;
    timeout(Duration::from_secs(2), async {
        entered.notified().await;
        src.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
            .unwrap();
        let idle = Arc::new(Notify::new());
        let done = idle.clone();
        src.add_probe(gst::PadProbeType::IDLE, move |_, _| {
            done.notify_one();
            gst::PadProbeReturn::Remove
        })
        .unwrap();
        if hold_through_tick {
            engine.capture_rebind_tick();
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert!(session.picture.removals.holds("rear"));
            assert!(session.leg_pad("rear").is_none());
            assert_eq!(src.peer().as_ref(), Some(&sink));
        }
        release.send(()).unwrap();
        idle.notified().await;
        assert!(
            released.load(Ordering::SeqCst),
            "rear push escaped the gate"
        );
    })
    .await
    .unwrap();
    // The first tick after the push unwinds must close and rejoin in one pass.
    engine.capture_rebind_tick();
    let joined = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .leg_pad("rear")
        .is_some();
    assert!(joined, "{}", rejoin_details(&engine));
    assert_eq!(old.current_state(), gst::State::Null);
    assert!(sink.parent().is_none());
    if spare {
        {
            let mut inner = engine.inner.lock();
            let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
            let due = ctx.committed_at["rear"] + Duration::from_secs(3);
            ctx.test_clock = Some(Arc::new(move || due));
        }
        engine.capture_rebind_tick();
    }
    let returned = current(&engine).0;
    engine.stop(None).await.unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::RollbackFailed);
    assert_eq!(reply.reason.as_deref(), Some("picture_unconfirmed_live"));
    assert_eq!(reply.state, StreamState::Streaming);
    assert_eq!(active, if spare { "front" } else { "standby" });
    assert!(!raw.is_empty() && raw.iter().all(|&y| y == if spare { 81 } else { 16 }));
    assert!(decoded_luma(&prefix, "mpegts").iter().all(|&y| if spare {
        (60..=85).contains(&y)
    } else {
        y < 8
    }));
    assert_eq!(returned, "rear");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_rollback_stays_unconfirmed_on_spare_after_inactive_loss() {
    silent_rollback(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_rollback_keeps_a_busy_rear_until_its_push_returns() {
    silent_rollback(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_rollback_stays_unconfirmed_on_black_after_inactive_loss() {
    silent_rollback(false, false).await;
}
