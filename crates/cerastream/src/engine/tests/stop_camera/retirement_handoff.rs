use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_retires_the_exact_session_while_the_old_queue_pad_is_held() {
    let cameras = Cameras::new(false, source());
    cameras.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 300,
        ..ChangeDeadlines::PRODUCTION
    });
    let (old, tail, pad) = queued_secondary(&cameras);
    let _eos_in = play_live(&cameras, &pad).await;
    let (parked, full) = watch_queue_tail(&tail, &pad);
    let (mut apply, mut observer, resume) = swap_held_at_layout_write(&cameras, &tail).await;
    reached(parked, "the old queue's held push").await;
    reached(full, "the old queue's overrun").await;
    assert_eq!(tail.property::<u32>("current-level-buffers"), 2);

    let mut stop = cameras.matched_stop(&mut observer).await;
    let slot = timeout(
        Duration::from_secs(2),
        until(&mut observer, |frame| {
            let inner = cameras.engine.inner.lock();
            frame["stream_id"] == cameras.stream
                && inner.session.is_none()
                && inner.retiring.is_some()
        }),
    )
    .await;
    let blocked = (pad.peer(), pad.is_blocked());
    let reply = if slot.is_ok() {
        Some(stop.next_with_timeout(BOUND).await)
    } else {
        None
    };
    resume.send(()).unwrap();
    let applied = apply.next_with_timeout(BOUND).await;
    let slot =
        slot.expect("Stop matched, but the old graph did not enter retirement before unpark");
    assert_view(&slot, "stopping", Some(&cameras.stream), false);
    assert!(slot["last_end"].is_null(), "{slot}");
    assert_eq!(blocked, (None, true));
    let reply = reply.unwrap();
    assert_eq!(reply["result"]["attempt_id"], cameras.stream, "{reply}");
    assert_eq!(reply["result"]["outcome"], "retiring", "{reply}");
    assert_eq!(applied["result"]["phase"], "rollback_failed", "{applied}");
    assert_eq!(applied["result"]["reason"], "stopped", "{applied}");
    let end = until_reaping(&cameras.engine, &mut observer, |frame| {
        frame["last_end"]["stream_id"] == cameras.stream
    })
    .await;
    assert_end(&end, &cameras.stream, "released", "operator");
    assert_eq!(cameras.pipeline.current_state(), gst::State::Null);
    assert!(old
        .iter()
        .all(|child| child.current_state() == gst::State::Null));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_not_live_apply_closes_the_next_old_camera_child() {
    let cameras = Cameras::new(false, source());
    cameras.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 300,
        ..ChangeDeadlines::PRODUCTION
    });
    let primary = cameras
        .source_of(&cameras.primary.id)
        .static_pad("src")
        .unwrap();
    let _eos_in = play_live(&cameras, &primary).await;
    let next = camera_stand_in(&cameras.secondary.id, 0);
    let first: HeldNull = glib::Object::builder()
        .property("name", capture_leg_element_name(&cameras.secondary.id, 1))
        .build();
    cameras.pipeline.add_many([&next, &first]).unwrap();
    next.sync_state_with_parent().unwrap();
    first.sync_state_with_parent().unwrap();
    {
        let mut inner = cameras.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.degraded_inputs.clear();
        session.legs.push(Leg {
            id: cameras.secondary.id.clone(),
            sink_pad: cameras.compositor.request_pad_simple("sink_1").unwrap(),
            elements: vec![next.clone().upcast(), first.clone().upcast()],
            is_capture: true,
            held_device: None,
            source_mode: None,
        });
    }
    let descending = Arc::new(AtomicBool::new(false));
    let parent = cameras.pipeline.downgrade();
    let from_parent = Arc::clone(&descending);
    let bus = cameras.pipeline.bus().unwrap();
    bus.set_sync_handler(move |_, message| {
        if let gst::MessageView::StateChanged(change) = message.view() {
            if parent.upgrade().is_some_and(|pipeline| {
                message.src() == Some(pipeline.upcast_ref())
                    && change.old() == gst::State::Playing
                    && change.current() == gst::State::Paused
            }) {
                from_parent.store(true, Ordering::Release);
            }
        }
        gst::BusSyncReply::Pass
    });
    let (first_entered, release_first) = hold_close(&first);
    let (next_entered, release_next) = hold_close(&next);
    let (entered, at_entry) = oneshot::channel();
    let (record, parent_descending) = (Arc::clone(&cameras.record), Arc::clone(&descending));
    *next.imp().closing.lock() = Some(Box::new(move || {
        let _ = entered.send((record.accepted(), parent_descending.load(Ordering::Acquire)));
    }));
    let (mut apply, mut observer, resume) =
        swap_held_at_layout_write(&cameras, &first.clone().upcast()).await;
    assert!(!descending.load(Ordering::Acquire));
    resume.send(()).unwrap();
    reached(
        first_entered,
        "the first old child's close (reverse leg order)",
    )
    .await;
    let mut stop = cameras.matched_stop(&mut observer).await;
    release_first.send(()).unwrap();
    reached(next_entered, "the next old child's close").await;
    let ownership = timeout(BOUND, at_entry).await.unwrap().unwrap();
    let reply = stop.next_with_timeout(BOUND).await;
    release_next.send(()).unwrap();

    assert_eq!(reply["result"]["outcome"], "retiring", "{reply}");
    let applied = apply.next_with_timeout(BOUND).await;
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    let end = until_reaping(&cameras.engine, &mut observer, |frame| {
        frame["last_end"]["stream_id"] == cameras.stream
    })
    .await;
    bus.unset_sync_handler();
    assert_end(&end, &cameras.stream, "released", "operator");
    assert_eq!(next.current_state(), gst::State::Null);
    assert_eq!(
        ownership,
        (true, true),
        "the next child's NULL must start after Stop matched and under the retiring pipeline"
    );
}
