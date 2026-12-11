use super::*;
use cerastream_core::sources::{CapsEntry, DeviceEvent, NullSink, DEFAULT_DEBOUNCE};
use gst::prelude::*;
use gstreamer as gst;

mod close_overlap;

const TEST_BOUND: Duration = Duration::from_secs(5);

#[test]
fn timing_open_failure_does_not_buy_a_usb_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    let present = dir.path().join("present");
    std::fs::write(&present, "").unwrap();
    let id = present.to_str().unwrap();
    let mut row = DiscoveredDevice::video("Camera", id).with_caps_entries(vec![CapsEntry::new(
        "video/x-raw",
    )
    .dims(0, 0)
    .framerate("0/1")]);
    row.path = Some(dir.path().join("missing").to_str().unwrap().to_owned());
    row.usb_attachment = Some(UsbAttachment {
        port: "usb:5-1".into(),
        bus: 5,
        number: 2,
        inode: 100,
    });
    let now = Instant::now();
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    discovery.reconcile(BTreeMap::from([(
        id.to_owned(),
        Node {
            row: row.clone(),
            capture: true,
            attachment: Attachment::fixture_present(id),
        },
    )]));
    discovery.rows.get_mut(id).unwrap().state = State::Timings(Box::new(row), now);
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let (checked, opened) = mpsc::channel();
    let (release, parked) = mpsc::channel();
    let parked = Arc::new(Mutex::new(parked));
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, move |job, attachment, entry| {
        let answer = workers::native_probe(job, attachment, entry);
        checked
            .send(matches!(
                answer,
                Answer::Timings(Some(DvProbe::Unsupported))
            ))
            .unwrap();
        let _ = parked.lock().unwrap().recv_timeout(TEST_BOUND);
        answer
    });
    assert!(
        opened.recv_timeout(TEST_BOUND).unwrap(),
        "timing open failed"
    );
    let (_, blocks) = discovery.collect(&registry, now + NATIVE_BOUND);
    release.send(()).unwrap();
    receive_worker(&mut discovery, id);
    assert!(
        blocks.is_empty(),
        "failed open never yielded a driver descriptor"
    );
}

#[test]
fn probe_admission_expiry_does_not_quarantine_an_untouched_camera() {
    let now = Instant::now();
    let deadline = now + NATIVE_BOUND;
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let mut discovery = Discovery {
        clock: Some(deadline),
        ..Discovery::default()
    };
    let mut inventory = nodes(&["0"]);
    inventory.get_mut("/dev/video0").unwrap().row.usb_attachment = Some(UsbAttachment {
        port: "usb:5-1".into(),
        bus: 5,
        number: 2,
        inode: 100,
    });
    discovery.reconcile(inventory);
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, |_, _, _| {
        panic!("an admission deadline expired before the worker ran")
    });
    receive_worker(&mut discovery, "/dev/video0");
    let (_, blocks) = discovery.collect(&registry, deadline);
    assert!(
        blocks.is_empty(),
        "a camera was quarantined without a native call"
    );
}

fn nodes(ids: &[&str]) -> BTreeMap<String, Node> {
    ids.iter()
        .map(|id| {
            let id = format!("/dev/video{id}");
            (
                id.clone(),
                Node {
                    row: DiscoveredDevice::video("Camera", &id),
                    capture: true,
                    attachment: Attachment::fixture(&id),
                },
            )
        })
        .collect()
}

#[test]
fn a_discrete_camera_does_not_take_a_timing_worker_slot() {
    let now = Instant::now();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    discovery.reconcile(nodes(&["0"]));
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, |job, _, entry| {
        assert!(entry.begin());
        let Job::Caps(mut row) = job else {
            panic!("initial worker must qualify modes")
        };
        row.dv_timings = Some(DvProbe::Unsupported);
        row.caps_entries.push(
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
        );
        Answer::Caps(Some(row))
    });
    receive_worker(&mut discovery, "/dev/video0");
    discovery.collect(&registry, now);
    discovery.dispatch(&registry, now + TIMINGS_PERIOD, &admit, |_, _, _| {
        Answer::Timings(None)
    });
    assert!(
        discovery.workers.is_empty(),
        "discrete modes spent a native slot"
    );
}

#[test]
fn first_healthy_camera_observation_never_publishes_provisional_modes() {
    let (events, observed) = mpsc::channel();
    let now = Instant::now();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        DEFAULT_DEBOUNCE,
        Arc::new(events),
    ));
    let (provider_events, provider_observed) = mpsc::channel();
    let mut provider = DeviceRegistry::with_debounce(DEFAULT_DEBOUNCE, Arc::new(provider_events));
    let qualified_at = now + Duration::from_millis(100);
    let mut discovery = Discovery {
        clock: Some(qualified_at),
        ..Discovery::default()
    };
    discovery.reconcile(nodes(&["0"]));
    let (release, blocked) = mpsc::channel();
    let (entered, probing) = mpsc::channel();
    let blocked = Arc::new(Mutex::new(blocked));
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, move |job, _, entry| {
        assert!(entry.begin());
        entered.send(()).unwrap();
        blocked
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let Job::Caps(mut row) = job else {
            panic!("expected caps probe")
        };
        row.caps_entries.push(
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
        );
        Answer::Caps(Some(row))
    });
    probing.recv_timeout(Duration::from_secs(5)).unwrap();
    DeviceRegistry::flush_shared(&registry, now + DEFAULT_DEBOUNCE, DeviceKind::Video);
    let listed = registry.lock().unwrap().contains("/dev/video0");
    let published = observed.try_recv();
    release.send(()).unwrap();
    assert!(
        !listed,
        "a healthy camera was listed before its modes were known"
    );
    assert!(matches!(published, Err(mpsc::TryRecvError::Empty)));
    let at = receive_worker(&mut discovery, "/dev/video0");
    assert_eq!(at, qualified_at);
    discovery.collect(&registry, at);

    // The mainline provider hands its already qualified row to the same
    // debounce contract. Compare first usable event and row on this schedule.
    let mut ready = DiscoveredDevice::video("Camera", "/dev/video0");
    ready.caps_entries.push(
        CapsEntry::new("image/jpeg")
            .dims(1280, 720)
            .framerate("30/1"),
    );
    provider.observe_added(ready, at);
    let first = at + DEFAULT_DEBOUNCE;
    let before = first.checked_sub(Duration::from_millis(1)).unwrap();
    assert_eq!(provider.flush(before), 0);
    DeviceRegistry::flush_shared(&registry, before, DeviceKind::Video);
    assert!(observed.try_recv().is_err());
    assert_eq!(provider.flush(first), 1);
    DeviceRegistry::flush_shared(&registry, first, DeviceKind::Video);
    assert_eq!(
        observed.recv_timeout(TEST_BOUND).unwrap(),
        provider_observed.recv_timeout(TEST_BOUND).unwrap()
    );
    assert_eq!(registry.lock().unwrap().list(), provider.list());
}

#[test]
fn a_stalled_node_does_not_block_another_node_or_retry_after_its_deadline() {
    let now = Instant::now();
    let (events, observed) = mpsc::channel();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(events),
    ));
    let mut discover = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    let mut inventory = nodes(&["0", "1", "2"]);
    for id in ["/dev/video0", "/dev/video2"] {
        inventory.get_mut(id).unwrap().row.usb_attachment = Some(UsbAttachment {
            port: "usb:5-1".into(),
            bus: 5,
            number: 2,
            inode: 100,
        });
    }
    discover.reconcile(inventory.clone());
    let (release, blocked) = mpsc::channel();
    let (entered, opens) = mpsc::channel();
    let blocked = Arc::new(Mutex::new(blocked));
    let probe = move |job, _: &Attachment, entry: &Entry<'_>| {
        assert!(entry.begin());
        let Job::Caps(mut row) = job else {
            panic!("a discrete mode needs no timing probe")
        };
        entered.send(row.id.clone()).unwrap();
        if row.id == "/dev/video0" {
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        row.caps_entries.push(
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
        );
        Answer::Caps(Some(row))
    };
    let admit: RefuseProbe = Arc::new(|_| false);
    discover.dispatch(&registry, now, &admit, probe.clone());
    let mut opened = vec![
        opens.recv_timeout(Duration::from_secs(5)).unwrap(),
        opens.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    opened.sort();
    assert_eq!(opened, ["/dev/video0", "/dev/video1"]);
    receive_worker(&mut discover, "/dev/video1");
    discover.collect(&registry, now);
    DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
    let DeviceEvent::DeviceAdded(ready) = observed.recv_timeout(TEST_BOUND).unwrap() else {
        panic!("healthy camera not announced");
    };
    assert_eq!(ready.id, "/dev/video1");
    assert!(!ready.caps_entries.is_empty());
    assert!(!discover.initial_done());
    let after = now + NATIVE_BOUND;
    discover.collect(&registry, after);
    assert!(discover.initial_done());
    DeviceRegistry::flush_shared(&registry, after, DeviceKind::Video);
    assert!(!registry
        .lock()
        .unwrap()
        .get("/dev/video1")
        .unwrap()
        .caps_entries
        .is_empty());
    release.send(()).unwrap();
    receive_worker(&mut discover, "/dev/video0");
    discover.collect(&registry, after);
    discover.reconcile(inventory);
    release.send(()).unwrap();
    discover.dispatch(&registry, after, &admit, probe);
    DeviceRegistry::flush_shared(&registry, after, DeviceKind::Video);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .list()
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["/dev/video0", "/dev/video1", "/dev/video2"]
    );
    assert_eq!(
        discover.workers.len(),
        1,
        "a late return was not retried exactly once for its attachment"
    );
    let retried = opens.recv_timeout(TEST_BOUND).unwrap();
    assert!(
        ["/dev/video0", "/dev/video2"].contains(&retried.as_str()),
        "the retry probed {retried}"
    );
    receive_worker(&mut discover, &retried);
}

#[test]
fn a_suppressed_capture_is_listed_without_entering_native_probe() {
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let mut discovery = Discovery::default();
    discovery.reconcile(nodes(&["0"]));
    let refuse: RefuseProbe = Arc::new(|row| row.id == "/dev/video0");
    let now = Instant::now();
    discovery.dispatch(&registry, now, &refuse, |_, _, _| {
        panic!("suppressed node opened")
    });
    DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
    let registry = registry.lock().unwrap();
    let row = registry.get("/dev/video0").unwrap();
    assert_eq!(row.dv_timings, Some(DvProbe::Unsupported));
    assert!(discovery.workers.is_empty());
}

#[test]
fn a_late_result_for_a_removed_node_never_publishes() {
    let now = Instant::now();
    let (events, observed) = mpsc::channel();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(events),
    ));
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    discovery.reconcile(nodes(&["0"]));
    let (release, blocked) = mpsc::channel::<()>();
    let blocked = Arc::new(Mutex::new(blocked));
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, move |job, _, entry| {
        assert!(entry.begin());
        blocked
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let Job::Caps(row) = job else {
            panic!("expected caps job");
        };
        Answer::Caps(Some(row))
    });
    assert_eq!(discovery.reconcile(BTreeMap::new()), ["/dev/video0"]);
    registry.lock().unwrap().observe_removed("/dev/video0", now);
    release.send(()).unwrap();
    assert_eq!(receive_worker(&mut discovery, "/dev/video0"), now);
    let (published, timed_out) = discovery.collect(&registry, now);
    assert!(!published && timed_out.is_empty());
    DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
    assert!(!registry.lock().unwrap().contains("/dev/video0"));
    assert!(matches!(
        observed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn a_waiting_camera_enters_when_one_full_pool_slot_is_released() {
    let now = Instant::now();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let ids: Vec<_> = (0..=MAX_WORKERS).map(|n| format!("{n:03}")).collect();
    let id_refs: Vec<_> = ids.iter().map(String::as_str).collect();
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    discovery.reconcile(nodes(&id_refs));
    let (entered, entries) = mpsc::channel();
    let (mut releases, mut waits) = (BTreeMap::new(), BTreeMap::new());
    for id in &ids {
        let (release, wait) = mpsc::channel::<()>();
        let id = format!("/dev/video{id}");
        releases.insert(id.clone(), release);
        waits.insert(id, Mutex::new(wait));
    }
    let waits = Arc::new(waits);
    let probe = move |job: Job, _: &Attachment, entry: &Entry<'_>| {
        assert!(entry.begin());
        let Job::Caps(row) = job else {
            panic!("this test expects one caps probe per endpoint");
        };
        entered.send(row.id.clone()).unwrap();
        let _ = waits[&row.id].lock().unwrap().recv_timeout(TEST_BOUND);
        Answer::Caps(Some(row))
    };
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, probe.clone());
    let opened: BTreeSet<_> = (0..MAX_WORKERS)
        .map(|_| entries.recv_timeout(TEST_BOUND).unwrap())
        .collect();
    let waiting = format!("/dev/video{MAX_WORKERS:03}");
    assert_eq!(opened.len(), MAX_WORKERS);
    assert!(!opened.contains(&waiting));
    assert!(discovery.pool_full);
    let finished = opened.first().unwrap();
    releases[finished].send(()).unwrap();
    receive_worker(&mut discovery, finished);
    discovery.collect(&registry, now);
    discovery.dispatch(&registry, now, &admit, probe);
    assert_eq!(entries.recv_timeout(TEST_BOUND).unwrap(), waiting);
    drop(releases);
    for id in opened.iter().filter(|id| *id != finished).chain([&waiting]) {
        receive_worker(&mut discovery, id);
    }
}

fn receive_worker(discover: &mut Discovery, id: &str) -> Instant {
    discover
        .workers
        .values_mut()
        .find(|worker| worker.id == id)
        .unwrap()
        .receive_exact(TEST_BOUND)
}

#[test]
fn a_usb_probe_that_returns_late_is_retried_not_left_quarantined() {
    let now = Instant::now();
    let registry = Mutex::new(DeviceRegistry::with_debounce(
        Duration::ZERO,
        Arc::new(NullSink),
    ));
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    let mut inventory = nodes(&["0"]);
    inventory.get_mut("/dev/video0").unwrap().row.usb_attachment = Some(UsbAttachment {
        port: "usb:5-1".into(),
        bus: 5,
        number: 2,
        inode: 100,
    });
    discovery.reconcile(inventory);
    let (release, blocked) = mpsc::channel();
    let blocked = Arc::new(Mutex::new(blocked));
    let (started, entered) = mpsc::channel();
    let admit: RefuseProbe = Arc::new(|_| false);
    discovery.dispatch(&registry, now, &admit, move |_, _, entry| {
        assert!(entry.begin());
        started.send(()).unwrap();
        blocked.lock().unwrap().recv_timeout(TEST_BOUND).unwrap();
        Answer::Caps(None)
    });
    entered.recv_timeout(TEST_BOUND).unwrap();
    discovery.collect(&registry, now + NATIVE_BOUND);
    assert!(matches!(
        discovery.rows["/dev/video0"].state,
        State::Quarantined
    ));
    release.send(()).unwrap();
    receive_worker(&mut discovery, "/dev/video0");
    discovery.collect(&registry, now + NATIVE_BOUND);
    assert!(
        discovery.expired.is_empty()
            && matches!(discovery.rows["/dev/video0"].state, State::Withheld),
        "a USB camera whose probe returned stayed quarantined without a block"
    );
}

struct StopOnDrop(Stop);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        *self.0 .0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.0 .1.notify_one();
    }
}

#[test]
fn a_retained_camera_parked_in_native_verification_never_stalls_inventory() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(
        cerastream_core::config::Config::default(),
        cerastream_hal::HardwareKind::Generic,
    ));
    let (events, published) = mpsc::channel();
    *engine.device_registry().lock().unwrap() =
        DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(events));
    let retained = gst::ElementFactory::make("fakesrc")
        .name(crate::engine::capture_rebind::bus_error::capture_leg_element_name("/dev/video0", 0))
        .build()
        .unwrap();
    retained.set_state(gst::State::Ready).unwrap();
    engine.kept_capture.retain_unconfirmed_close(&retained);
    let stop: Stop = Arc::new((Mutex::new(false), Condvar::new()));
    let _stop_on_exit = StopOnDrop(Arc::clone(&stop));
    // Its native state read now waits for as long as this test holds the lock.
    let parked = retained.object_lock();

    let (probed, probes) = mpsc::channel();
    let (ready, _initial) = mpsc::sync_channel(1);
    let (exited, exit) = mpsc::channel();
    let refuse = admission(&engine, &stop);
    let registry = engine.device_registry();
    let flag = Arc::clone(&stop);
    let coordinator = thread::spawn(move || {
        run(
            refuse,
            &registry,
            &flag,
            ready,
            || Ok(nodes(&["0", "1"])),
            move |job, _, entry| {
                let Job::Caps(mut row) = job else {
                    panic!("a new camera is qualified first")
                };
                probed.send(row.id.clone()).unwrap();
                assert!(entry.begin());
                row.dv_timings = Some(DvProbe::Unsupported);
                row.caps_entries.push(
                    CapsEntry::new("image/jpeg")
                        .dims(1280, 720)
                        .framerate("30/1"),
                );
                Answer::Caps(Some(row))
            },
        );
        let _ = exited.send(());
    });

    let qualified = loop {
        match published
            .recv_timeout(TEST_BOUND)
            .expect("no healthy camera was published while a retained one was parked")
        {
            DeviceEvent::DeviceAdded(row) if row.id == "/dev/video1" => break row,
            _ => {}
        }
    };
    assert!(!qualified.caps_entries.is_empty());
    let listed = engine.list_devices_result();
    assert!(
        listed
            .devices
            .iter()
            .any(|device| device.device_path == "/dev/video1"
                && device.modes.as_ref().is_some_and(|modes| !modes.is_empty())),
        "list-devices lacked the healthy camera's qualified row: {listed:?}"
    );
    *stop.0.lock().unwrap() = true;
    stop.1.notify_one();
    exit.recv_timeout(TEST_BOUND)
        .expect("discovery shutdown waited on the parked camera");
    assert_eq!(
        probes.try_iter().collect::<Vec<_>>(),
        ["/dev/video1"],
        "discovery probed the retained camera"
    );
    drop(parked);
    coordinator.join().unwrap();
}

#[test]
fn a_released_camera_gets_modes_while_its_close_is_rechecked() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(
        cerastream_core::config::Config::default(),
        cerastream_hal::HardwareKind::Generic,
    ));
    let id = "/dev/video0";
    let retained = gst::ElementFactory::make("fakesrc")
        .name(crate::engine::capture_rebind::bus_error::capture_leg_element_name(id, 0))
        .build()
        .unwrap();
    retained.set_state(gst::State::Ready).unwrap();
    engine.kept_capture.retain_unconfirmed_close(&retained);
    let (events, published) = mpsc::channel();
    let registry = engine.device_registry();
    *registry.lock().unwrap() = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(events));
    let now = Instant::now();
    let mut discovery = Discovery {
        clock: Some(now),
        ..Discovery::default()
    };
    let inventory = nodes(&["0"]);
    let row = inventory[id].row.clone();
    discovery.reconcile(inventory);
    let stop: Stop = Arc::new((Mutex::new(false), Condvar::new()));
    let refuse = admission(&engine, &stop);

    let parked = retained.object_lock();
    discovery.dispatch(&registry, now, &refuse, |_, _, _| {
        panic!("a camera without a close verdict must not be probed")
    });
    assert!(discovery.workers.is_empty());
    DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
    let DeviceEvent::DeviceAdded(provisional) = published.recv_timeout(TEST_BOUND).unwrap() else {
        panic!("expected the withheld camera to be listed")
    };
    assert_eq!(provisional.id, id);
    assert!(provisional.caps_entries.is_empty());
    drop(parked);
    assert!(engine.camera_retained(&row, TEST_BOUND));

    // The native close finishes without the release owner forgetting this element.
    retained.set_state(gst::State::Null).unwrap();
    assert!(!engine.camera_retained(&row, TEST_BOUND));
    let recheck = retained.object_lock();
    discovery.dispatch(&registry, now, &refuse, |job, _, entry| {
        let Job::Caps(mut row) = job else {
            panic!("the returning camera needs its first caps probe")
        };
        assert!(entry.begin());
        row.dv_timings = Some(DvProbe::Unsupported);
        row.caps_entries.push(
            CapsEntry::new("image/jpeg")
                .dims(1280, 720)
                .framerate("30/1"),
        );
        Answer::Caps(Some(row))
    });
    receive_worker(&mut discovery, id);
    assert!(
        discovery.collect(&registry, now).0,
        "the worker refused the released camera while its NULL recheck was parked"
    );
    DeviceRegistry::flush_shared(&registry, now, DeviceKind::Video);
    let DeviceEvent::DeviceAdded(qualified) = published.recv_timeout(TEST_BOUND).unwrap() else {
        panic!("expected a qualified upsert")
    };
    assert_eq!(qualified.id, id);
    assert!(!qualified.caps_entries.is_empty());
    let listed = engine.list_devices_result();
    assert!(
        listed.devices.iter().any(|device| device.device_path == id
            && device.modes.as_ref().is_some_and(|modes| !modes.is_empty())),
        "list-devices lacked the returning camera's modes: {listed:?}"
    );
    drop(recheck);
}
