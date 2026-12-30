use super::*;
use parking_lot::Mutex;
use std::sync::atomic::AtomicBool;

// Only the live graph sees this queue. The separate camera probe runs normally.
pub(super) fn withhold(
    engine: &Engine,
) -> (
    tokio::sync::oneshot::Receiver<gst::Element>,
    Arc<AtomicBool>,
) {
    let pipeline = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .clone();
    let (first, seen) = tokio::sync::oneshot::channel();
    let first = Arc::new(Mutex::new(Some(first)));
    let release = Arc::new(AtomicBool::new(false));
    let allow = release.clone();
    pipeline.connect_element_added(move |_, element| {
        if element.type_().name() != "GstQueue"
            || crate::engine::capture_rebind::bus_error::capture_leg_id_from_element_name(
                &element.name(),
            ) != Some("third")
        {
            return;
        }
        let first = first.clone();
        let allow = allow.clone();
        element
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
                if allow.load(Ordering::Acquire) {
                    return gst::PadProbeReturn::Remove;
                }
                let sent = first.lock().take();
                if let Some(tx) = sent {
                    let _ = tx.send(pad.parent_element().unwrap());
                }
                gst::PadProbeReturn::Drop
            })
            .unwrap();
    });
    (seen, release)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previous_inset_moves_until_the_live_replacement_delivers() {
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
    let writes = Arc::new(Mutex::new(Vec::new()));
    let pad = {
        let mut inner = engine.inner.lock();
        let layout = inner
            .session
            .as_mut()
            .unwrap()
            .composition
            .as_mut()
            .unwrap();
        layout.property_writes = Some(writes.clone());
        layout.element.static_pad("sink_1").unwrap()
    };
    let old = pad.peer().unwrap();
    let mut rows = stage.rows();
    rows.push(device("third", "serial-C", sizes(THIRD)));
    *engine.device_registry_guard() = registry_with_devices(rows);
    let (seen, release) = withhold(&engine);
    let worker = tokio::spawn(async move {
        let delta =
            json!({"composition":{"secondary_input_id":"third","layout":"pip-bottom-left"}});
        engine
            .change_config(serde_json::from_value(delta).unwrap())
            .await
            .unwrap()
    });
    let _tail = tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pad.peer().as_ref(),
        Some(&old),
        "the live open displaced the working inset before its first picture"
    );
    for _ in 0..12 {
        camera_pictures::arrives(pair).await.unwrap();
    }
    assert!(writes.lock().is_empty());
    assert!(!worker.is_finished());
    let next = Look {
        inset: Some(THIRD),
        ..pair
    };
    camera_pictures::expect(vec![(1, next)]);
    release.store(true, Ordering::Release);
    assert_eq!(worker.await.unwrap().phase, ConfigChangePhase::Applied);
    camera_pictures::arrives(next).await.unwrap();
    stage.stop().await.unwrap();
}
