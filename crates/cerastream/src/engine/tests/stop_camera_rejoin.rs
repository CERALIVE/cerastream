use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_stop_releases_a_partially_activated_camera_rejoin() {
    let mut spec = GraphSpec::new();
    let camera = spec.push(ElementSpec::new("videotestsrc"));
    let tail = spec.push(ElementSpec::new("identity"));
    spec.link(camera, tail);
    let cameras = Cameras::new(false, spec);
    cameras.pipeline.set_state(gst::State::Ready).unwrap();
    // A Stop must report outstanding release without waiting on a real timer.
    cameras.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let (mut observer, _) = observe(&cameras.server).await;

    // Let the admitted tail start but park the source before its own admission.
    let (at_tail, start_tail) = cameras.hold("rejoin-activate", true);
    let tick = cameras.tick();
    reached(at_tail, "the rejoin tail's activation").await;
    let (at_source, resume_source) = cameras.hold("rejoin-activate", false);
    start_tail.send(()).unwrap();
    reached(at_source, "the rejoin source's activation entry").await;
    let source_name = capture_leg_element_name(&cameras.secondary.id, 0);
    let source = cameras.pipeline.by_name(&source_name).unwrap();
    let tail = cameras
        .pipeline
        .by_name(&capture_leg_element_name(&cameras.secondary.id, 1))
        .unwrap();
    let pad = cameras.compositor.static_pad("sink_1").unwrap();
    assert!(pad.is_linked(), "the camera has not been spliced in");
    assert_eq!(tail.current_state(), gst::State::Ready);
    assert_eq!(source.current_state(), gst::State::Null);

    // A final NULL state alone would miss a source opened and then closed.
    let opened = Arc::new(AtomicBool::new(false));
    let opened_on_bus = Arc::clone(&opened);
    let bus = cameras.pipeline.bus().unwrap();
    bus.set_sync_handler(move |_, message| {
        if matches!(message.view(), gst::MessageView::StateChanged(change)
            if change.current() == gst::State::Ready)
            && message.src().is_some_and(|src| src.name() == source_name)
        {
            opened_on_bus.store(true, Ordering::Release);
        }
        gst::BusSyncReply::Pass
    });

    let mut stop = cameras.matched_stop(&mut observer).await;
    let reply = stop.next_with_timeout(BOUND).await;
    assert_eq!(
        reply["result"],
        json!({"state":"stopping","attempt_id":cameras.stream,"outcome":"retiring"}),
        "Stop replied while the rejoin still held the graph: {reply}"
    );
    let pending = view(&cameras.server).await;
    assert_view(&pending, "stopping", Some(&cameras.stream), false);
    assert!(pending.get("last_end").is_none(), "{pending}");

    resume_source.send(()).unwrap();
    let idle = timeout(
        BOUND,
        until(&mut observer, |frame| frame["state"] == "idle"),
    )
    .await
    .expect("Stop did not publish Idle after the rejoin unwound");
    joined(tick);
    bus.unset_sync_handler();

    assert_view(&idle, "idle", None, true);
    assert_end(&idle, &cameras.stream, "released", "operator");
    assert!(
        cameras.compositor.static_pad("sink_1").is_none() && !pad.is_linked(),
        "Stop reported release but left the returning camera's pad attached"
    );
    for element in [source, tail] {
        assert!(
            element.parent().is_none() && element.current_state() == gst::State::Null,
            "Stop reported release but did not remove and close {}",
            element.name()
        );
    }
    assert!(
        !opened.load(Ordering::Acquire),
        "the returning camera opened after the operator Stop matched"
    );
}
