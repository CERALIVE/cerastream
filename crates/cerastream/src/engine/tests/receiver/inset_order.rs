use super::*;
use crate::engine::composition::{SWAP_WRITTEN_HELD, WRITE_HELD};
use gstreamer_base::{prelude::*, Aggregator, AggregatorPad};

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

// Observe the replacement's own buffer selected and emitted under the old opacity.
async fn transparent_output(element: &gst::Element, pad: &gst::Pad) {
    let compositor = element.clone().downcast::<Aggregator>().unwrap();
    let inset = pad.clone().downcast::<AggregatorPad>().unwrap();
    let peer = pad.peer().unwrap();
    let buffers = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new()));
    let input = buffers.clone();
    let probe = peer
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                let mut recent = input.lock();
                if recent.len() == 3 {
                    recent.pop_front();
                }
                recent.push_back(buffer.clone());
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let stamp = Arc::new(parking_lot::Mutex::new(None));
    let selected = stamp.clone();
    let handler = compositor.connect_samples_selected(move |agg, _, pts, _, _, _| {
        let sample = agg.peek_next_sample(&inset);
        let own = sample
            .as_ref()
            .and_then(|s| s.buffer())
            .is_some_and(|b| buffers.lock().iter().any(|v| v.as_ptr() == b.as_ptr()));
        *selected.lock() = pts.filter(|_| own);
    });
    let (sent, seen) = tokio::sync::oneshot::channel();
    let sent = parking_lot::Mutex::new(Some(sent));
    let src = element.static_pad("src").unwrap();
    let out = src
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let pts = info.buffer().and_then(|b| b.pts());
            if pts.is_some() && pts == *stamp.lock() {
                let tx = sent.lock().take();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .expect("replacement selected for a transparent output")
        .unwrap();
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    assert_eq!(pad.property::<f64>("alpha"), 0.0);
    src.remove_probe(out);
    compositor.disconnect(handler);
    peer.remove_probe(probe);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transparent_output_before_the_writes_cannot_install_a_visible_inset() {
    if !isolated() {
        return;
    }
    set_up(HD, 30);
    let mut stage = Stage::start(2, true, false).await;
    let engine = stage.engine.clone();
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
    let hidden =
        json!({"composition":{"layout":"pip-top-right","secondary_input_id":"rear","alpha":0.0}});
    assert_eq!(
        stage.change(&hidden).await,
        Some(ConfigChangePhase::Applied)
    );
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    // The test writer records properties. Mirror its opacity on the real software pad.
    pad.set_property("alpha", 0.0_f64);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(rows);
    let src = element.static_pad("src").unwrap();
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_output = held.clone();
    let probe = src
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if drop_output.load(Ordering::Acquire) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        })
        .unwrap();
    let (entered, before) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    WRITE_HELD.lock().push((element.clone(), (entered, wait)));
    let (done, after) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    SWAP_WRITTEN_HELD
        .lock()
        .push((element.clone(), (done, wait)));
    let worker = tokio::spawn(async move {
        let edit = json!({"composition":{"layout":"pip-bottom-left","secondary_input_id":"third","alpha":1.0}});
        engine
            .change_config(serde_json::from_value(edit).unwrap())
            .await
            .unwrap()
    });
    before.await.unwrap();
    transparent_output(&element, &pad).await;
    held.store(true, Ordering::Release);
    resume.send(()).unwrap();
    after.await.unwrap();
    pad.set_property("alpha", 1.0_f64);
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result.phase,
        ConfigChangePhase::Reverted,
        "no visible replacement output: {result:?}"
    );
    assert_eq!(
        result.reason.as_deref(),
        Some("inset camera did not deliver a composed picture in time")
    );
    pad.set_property("alpha", 0.0_f64);
    src.remove_probe(probe);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    stage.stop().await.unwrap();
}
