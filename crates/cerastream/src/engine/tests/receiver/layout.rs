use super::*;
use crate::engine::composition::{CompositionProperty as Property, REFUSED_ON_HOST, WRITE_REFUSED};
use crate::engine::config_change_tests::kept_link::{delivery::program, Receiver};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_inset_undo_then_main_first_loss_standby_and_rejoin() {
    history(MAIN, SECOND).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_inset_undo_then_inset_first_loss_standby_and_rejoin() {
    history(SECOND, MAIN).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_the_linked_inset_before_its_first_picture_keeps_the_previous_pair() {
    replacement(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_the_installed_inset_keeps_it_as_the_return_target() {
    replacement(true).await;
}

/// The undo opens the pair again, and its inset fails before that graph has proved itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inset_error_before_the_undo_is_proved_hands_over_to_the_main() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = Stage::start(2, true, false).await;
    let engine = Arc::clone(&stage.engine);
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    let (entered, launched) = tokio::sync::oneshot::channel();
    let (resume, held) = tokio::sync::oneshot::channel();
    *engine.program_delivery_barrier.lock() = Some((entered, held));
    let owner = Arc::clone(&engine);
    let change = tokio::spawn(async move {
        let edit = serde_json::from_value(impossible()).unwrap();
        owner.change_config(edit).await.unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), launched)
        .await
        .unwrap()
        .unwrap();
    let source = {
        let inner = engine.inner.lock();
        assert!(inner.rebuild.restoring, "the undo, not the refused change");
        let session = inner.session.as_ref().unwrap();
        let mut legs = session.legs.iter();
        legs.find(|leg| leg.id == "rear").unwrap().elements[0].clone()
    };
    stage.pull(SECOND);
    gst::element_error!(source, gst::ResourceError::Read, ("inset unplugged"));
    resume.send(()).unwrap();
    let reply = change.await.unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.composition.is_none(), "the main has a graph alone");
        assert_eq!(session.active, "front");
    }
    stage.settle().await.unwrap();
    assert_eq!(stage.viewers_see().await.unwrap(), Some(Look::one(MAIN)));
    stage.plug_in(SECOND, false);
    stage.settle().await.unwrap();
    camera_pictures::arrives(pair).await.unwrap();
    stage.stop().await.unwrap();
}

async fn replacement(installed: bool) {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = Stage::start(2, true, false).await;
    let engine = Arc::clone(&stage.engine);
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    let previous = engine.known_good_confirmed().unwrap().composition;
    let element = {
        let mut inner = engine.inner.lock();
        let layout = inner
            .session
            .as_mut()
            .unwrap()
            .composition
            .as_mut()
            .unwrap();
        layout.property_writes = Some(Arc::new(parking_lot::Mutex::new(Vec::new())));
        layout.element.clone()
    };
    let mut all = stage.rows();
    all.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(all);
    let next = json!({"secondary_input_id":"third","layout":"pip-bottom-left"});
    let delta = json!({"composition":next,"attempt_id":"replace"});
    let owner = Arc::clone(&engine);
    let change = async move {
        owner
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap()
    };
    let lose = || {
        GONE.lock().push("third".into());
        stage.list();
    };
    if installed {
        let new_pair = Look {
            inset: Some(THIRD),
            ..pair
        };
        camera_pictures::expect(vec![(1, new_pair)]);
        assert_eq!(change.await.phase, ConfigChangePhase::Applied);
        camera_pictures::arrives(new_pair).await.unwrap();
        camera_pictures::expect(vec![(1, Look::one(MAIN))]);
        lose();
        engine.settled_rebind_tick();
        camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
        let inner = engine.inner.lock();
        assert!(inner.session.as_ref().unwrap().cameras.is_lost("third"));
        assert_eq!(
            inner.intent.intended.as_ref().unwrap().composition,
            Some(serde_json::from_value(next).unwrap())
        );
    } else {
        // The probe can play. Withhold only the replacement's pictures in the live graph.
        let pad = element.static_pad("sink_1").unwrap();
        let old = pad.peer().unwrap();
        let (withheld, _allow) = live_tail::withhold(&engine);
        let loss = async {
            tokio::time::timeout(Duration::from_secs(5), withheld)
                .await
                .expect("the replacement opened in the live graph")
                .unwrap();
            assert_eq!(pad.peer(), Some(old));
            lose();
        };
        let worker = tokio::spawn(change);
        loss.await;
        let reply = worker.await.unwrap();
        stage.rests().await;
        let saved = engine.known_good_confirmed().unwrap().composition;
        let intended = engine
            .inner
            .lock()
            .intent
            .intended
            .as_ref()
            .unwrap()
            .composition
            .clone();
        let undo = stage.change(&impossible()).await;
        assert_eq!(
            reply.phase,
            ConfigChangePhase::Reverted,
            "{reply:?}, next edit: {undo:?}"
        );
        assert_eq!(undo, Some(ConfigChangePhase::Reverted));
        assert_eq!(saved, previous);
        assert_eq!(intended, previous);
        assert_eq!(engine.known_good_confirmed().unwrap().composition, previous);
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
        assert_eq!(stage.viewers_see().await.unwrap(), Some(pair));
    }
    stage.stop().await.unwrap();
}

async fn failed_swap(stage: &mut Stage) {
    // GStreamer's software compositor has no hardware preset setter. Substitute
    // only that writer, retaining the real pads, capture swap and rollback graph.
    let engine = &stage.engine;
    let proven = engine.known_good_confirmed().unwrap();
    let writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (pipeline, element, old) = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let layout = session.composition.as_mut().unwrap();
        assert_eq!(Some(layout.config()), proven.composition.as_ref());
        layout.property_writes = Some(Arc::clone(&writes));
        (
            session.pipeline.clone(),
            layout.element.clone(),
            layout.config().layout,
        )
    };
    let mut all = stage.rows();
    all.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(all);
    let faults = [Property::Alpha(0.5), Property::Layout(old)];
    WRITE_REFUSED
        .lock()
        .extend(faults.map(|p| (element.clone(), p)));
    let next = json!({"secondary_input_id":"third","layout":"pbp-left-right","alpha":0.5});
    let requested: CompositionConfig = serde_json::from_value(next.clone()).unwrap();
    let delta = json!({"composition":next,"attempt_id":"swap"});
    let reply = engine
        .change_config(serde_json::from_value(delta).unwrap())
        .await
        .unwrap();
    assert_eq!(reply.attempt_id, "swap");
    assert_eq!(
        *REFUSED_ON_HOST.lock(),
        faults,
        "forward and inverse must both fail"
    );
    assert!(writes.lock().contains(&Property::Layout(requested.layout)));
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(reply.state, StreamState::Streaming);
    assert_ne!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        pipeline
    );
    stage.list();
    stage.rests().await;
    assert_eq!(
        engine.known_good_confirmed().unwrap().composition,
        proven.composition
    );
}

async fn history(first: usize, second: usize) {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let epoch = Instant::now();
    let receiver = Receiver::measured();
    let mut stage = Stage::routed(2, Set::new(true), false, Some(receiver.port)).await;
    let stream = stage.engine.inner.lock().current_stream().unwrap();
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    let mut phases = Vec::new();
    for (i, expected) in [
        pair,
        pair,
        Look::one(second),
        Look::BLACK,
        Look::one(second),
        pair,
    ]
    .into_iter()
    .enumerate()
    {
        match i {
            0 => {}
            1 => failed_swap(&mut stage).await,
            2 => stage.unplug(first),
            3 => stage.unplug(second),
            4 => stage.plug_in(second, false),
            5 => stage.plug_in(first, false),
            _ => unreachable!(),
        }
        stage.settle().await.unwrap();
        assert_eq!(stage.look().unwrap(), Some(expected));
        assert_eq!(
            stage.engine.inner.lock().current_stream().as_ref(),
            Some(&stream)
        );
        phases.push((receiver.phase(&stage.engine, 36), expected));
    }
    let bytes = receiver.stop_and_finish(&stage.engine, epoch).await;
    camera_pictures::none_was_wrong().unwrap();
    let frames = program(&bytes, camera_pictures::regions);
    for (range, expected) in phases {
        let mut previous = None;
        let mut moved = [false; 2];
        let mut count = 0;
        for (_, size, (look, marks)) in frames.iter().filter(|(p, ..)| range.contains(p)) {
            assert_eq!(size, "1280x720");
            assert_eq!(*look, expected);
            if let Some(old) = previous.replace(*marks) {
                for i in 0..2 {
                    moved[i] |= old[i] != marks[i];
                }
            }
            count += 1;
        }
        assert!(count >= 36);
        assert_eq!(moved, [expected.main.is_some(), expected.inset.is_some()]);
    }
}
