use super::*;
use crate::engine::composition::SWAP_WRITTEN_HELD;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_inset_error_then_rejoin_still_reports_the_reverted_pair() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = Stage::start(2, true, false).await;
    let engine = stage.engine.clone();
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    let (pipeline, source) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let leg = session.legs.iter().find(|leg| leg.id == "rear").unwrap();
        (session.pipeline.clone(), leg.elements[0].clone())
    };
    assert_eq!(
        crate::engine::capture_rebind::bus_error::attribute_bus_error(Some(source.upcast_ref()))
            .as_deref(),
        Some("rear")
    );
    stage.pull(SECOND);
    source
        .post_message(
            gst::message::Error::builder(gst::ResourceError::Read, "installed rear read failed")
                .src(&source)
                .build(),
        )
        .unwrap();
    // No rebind tick until the real bus thread has removed the installed input.
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .cameras
        .is_lost("rear"));
    stage.plug_in(SECOND, false);
    stage.settle().await.unwrap();
    camera_pictures::arrives(pair).await.unwrap();
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        pipeline
    );
    finish_wait(stage, engine, pair, During::Replacement).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_new_picture_before_install() {
    during_swap(Fault::None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previous_inset_error_after_link_does_not_detach_the_new_camera() {
    during_swap(Fault::Rear).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_fail_after_link_previous_first() {
    during_swap(Fault::RearFirst).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_fail_after_link_replacement_first() {
    during_swap(Fault::ThirdFirst).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    Rear,
    RearFirst,
    ThirdFirst,
}

pub(super) fn fail(element: &gst::Element) {
    element
        .post_message(
            gst::message::Error::builder(gst::ResourceError::Read, "camera read failed")
                .src(element)
                .build(),
        )
        .unwrap();
}

pub(super) async fn fail_rear(engine: &Engine) {
    let (pipeline, rear) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (
            session.pipeline.clone(),
            session
                .legs
                .iter()
                .find(|l| l.id == "rear")
                .unwrap()
                .elements[0]
                .clone(),
        )
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = parking_lot::Mutex::new(Some(tx));
    let source = rear.downgrade();
    let handler = pipeline.connect_element_removed(move |_, child| {
        if source.upgrade().as_ref() == Some(child) {
            let send = tx.lock().take();
            if let Some(tx) = send {
                let _ = tx.send(());
            }
        }
    });
    fail(&rear);
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("bus removed rear")
        .unwrap();
    pipeline.disconnect(handler);
}

async fn during_swap(fault: Fault) {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let stage = Stage::start(2, true, false).await;
    let engine = stage.engine.clone();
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
        layout.property_writes = Some(Arc::default());
        layout.element.clone()
    };
    let pad = element.static_pad("sink_1").unwrap();
    let initial = pad.peer().unwrap();
    let crossed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = crossed.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |sink, _| {
        if sink.peer().as_ref() != Some(&initial) {
            seen.store(true, Ordering::Release);
        }
        gst::PadProbeReturn::Ok
    })
    .unwrap();
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(rows);
    let (done, written) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    SWAP_WRITTEN_HELD.lock().push((element, (done, wait)));
    let owner = engine.clone();
    let worker = tokio::spawn(async move {
        let edit = json!({"composition":{"layout":"pip-bottom-left","secondary_input_id":"third","alpha":1.0}});
        owner
            .change_config(serde_json::from_value(edit).unwrap())
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), written)
        .await
        .unwrap()
        .unwrap();
    let third = pad.peer().unwrap().parent_element().unwrap();
    if fault == Fault::None {
        let baseline = camera_pictures::sent(MAIN);
        tokio::time::timeout(Duration::from_secs(2), async {
            while camera_pictures::sent(MAIN) < baseline + 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let early = crossed.load(Ordering::Acquire);
        if early {
            release.send(()).unwrap();
            worker.await.unwrap();
            panic!("new inset reached compositor before install");
        }
    }
    if fault == Fault::ThirdFirst {
        fail(&third);
    }
    if fault != Fault::None {
        fail_rear(&engine).await;
    }
    if fault == Fault::RearFirst {
        fail(&third);
    }
    let next = if matches!(fault, Fault::None | Fault::Rear) {
        Look {
            inset: Some(THIRD),
            ..pair
        }
    } else {
        Look::one(MAIN)
    };
    camera_pictures::expect(vec![(1, next)]);
    release.send(()).unwrap();
    let result = worker.await.unwrap();
    if next.inset.is_some() {
        assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    } else {
        assert_reverted(&engine, &result, previous);
    }
    camera_pictures::arrives(next).await.unwrap();
    stage.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusing_the_prelink_caps_keeps_the_program_and_the_previous_pair() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let stage = Stage::start(2, true, false).await;
    let engine = stage.engine.clone();
    let pair = Look {
        main: Some(MAIN),
        inset: Some(SECOND),
    };
    camera_pictures::arrives(pair).await.unwrap();
    let (graph, pad) = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let layout = session.composition.as_mut().unwrap();
        layout.property_writes = Some(Arc::default());
        (
            session.pipeline.clone(),
            layout.element.static_pad("sink_1").unwrap(),
        )
    };
    let previous = engine.known_good_confirmed().unwrap().composition;
    let old = pad.peer().unwrap();
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(rows);
    let (seen, allow) = live_tail::withhold(&engine);
    let owner = engine.clone();
    let worker = tokio::spawn(async move {
        let edit = json!({"composition":{"layout":"pip-top-right","secondary_input_id":"third"}});
        owner
            .change_config(serde_json::from_value(edit).unwrap())
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap()
        .unwrap();
    let refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = refused.clone();
    let probe = pad
        .add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if let Some(gst::QueryViewMut::AcceptCaps(q)) = info.query_mut().map(|q| q.view_mut()) {
                q.set_result(false);
                flag.store(true, Ordering::Release);
                return gst::PadProbeReturn::Handled;
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    allow.store(true, Ordering::Release);
    let reply = worker.await.unwrap();
    pad.remove_probe(probe);
    assert!(
        refused.load(Ordering::Acquire),
        "no admission query before swap: {reply:?}"
    );
    assert_reverted(&engine, &reply, previous);
    assert_eq!(pad.peer().as_ref(), Some(&old));
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().pipeline,
        graph
    );
    camera_pictures::arrives(pair).await.unwrap();
    stage.stop().await.unwrap();
}
