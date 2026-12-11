use super::*;

#[test]
fn timing_worker_does_not_hold_capture_close_or_list_probe_admission() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(
        cerastream_core::config::Config::default(),
        cerastream_hal::HardwareKind::Generic,
    ));
    let camera = |id| {
        let element = gst::ElementFactory::make("fakesrc")
            .name(crate::engine::capture_rebind::bus_error::capture_leg_element_name(id, 0))
            .build()
            .unwrap();
        element.set_state(gst::State::Ready).unwrap();
        element
    };
    let now = Instant::now();
    let id = "/dev/video0";
    let mut inventory = nodes(&["0"]);
    let row = &mut inventory.get_mut(id).unwrap().row;
    row.caps_entries
        .push(CapsEntry::new("video/x-raw").dims(0, 0).framerate("0/1"));
    let row = Box::new(row.clone());
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    discovery.reconcile(inventory);
    discovery.rows.get_mut(id).unwrap().state = State::Timings(row, now);
    let stop: Stop = Arc::new((Mutex::new(false), Condvar::new()));
    let registry = engine.device_registry();
    let (entered, at_read) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let receiver = camera(id);
    let peer = camera("/dev/video1");
    let graph = gst::Pipeline::new();
    graph.add_many([&receiver, &peer]).unwrap();
    graph.set_state(gst::State::Ready).unwrap();
    discovery.dispatch(
        &registry,
        now,
        &admission(&engine, &stop),
        move |job, _, entry| {
            assert!(matches!(job, Job::Timings(_)));
            assert!(entry.begin());
            entered.send(()).unwrap();
            let _release = wait.lock().unwrap().recv();
            Answer::Timings(Some(DvProbe::Unsupported))
        },
    );
    at_read
        .recv_timeout(TEST_BOUND)
        .expect("worker never entered timings read");

    assert_eq!(
        engine.kept_capture.read_inventory_timings(id, || ()),
        Some(())
    );
    assert!(
        engine.kept_capture.close(&graph),
        "discovery held the graph's close"
    );
    assert_eq!(graph.current_state(), gst::State::Null);
    assert_eq!(peer.current_state(), gst::State::Null);

    release.send(()).unwrap();
    receive_worker(&mut discovery, id);
}
