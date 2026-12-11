use super::*;
use cerastream_core::sources::{DvMode, DvProbe};
use cerastream_ipc::messages::ListDevicesResult;

fn receiver(id: &str) -> DiscoveredDevice {
    DiscoveredDevice::video("receiver", id).with_caps_entries(vec![CapsEntry::new("video/x-raw")
        .dims(1920, 1080)
        .framerate("0/1")])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inventory_keeps_cached_timings_but_does_not_probe_a_cache_miss_during_close() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
    let mut receiver = receiver("/dev/video-inventory-sample");
    discover(&engine, &[&receiver]);
    let camera = camera_stand_in(&receiver.id, 0);
    let (native, release) = hold_close(&camera);
    let closing = {
        let (engine, camera) = (Arc::clone(&engine), camera.clone());
        std::thread::spawn(move || {
            engine
                .kept_capture
                .closing_camera_nodes(camera.upcast_ref(), crate::engine::mic_routes::request_null)
        })
    };
    reached(native, "the receiver's native NULL").await;

    let fallback = |_: &str| panic!("List probed a receiver already closing");
    let cold = engine.list_devices_with_dv_probe(fallback);
    receiver.dv_timings = Some(DvProbe::Locked(DvMode {
        width: 1280,
        height: 720,
        framerate: "60000/1001".into(),
    }));
    discover(&engine, &[&receiver]);
    let warm = engine.list_devices_with_dv_probe(fallback);
    release.send(()).unwrap();
    assert!(closing.join().unwrap());

    assert_eq!(cold.devices[0].input_id, receiver.id);
    assert_eq!(warm.devices[0].input_id, receiver.id);
    assert_eq!(cold.devices[0].caps.as_ref().unwrap()[0].width, Some(1920));
    let cap = &warm.devices[0].caps.as_ref().unwrap()[0];
    assert_eq!(
        (cap.width, cap.framerate.as_deref()),
        (Some(1280), Some("60000/1001"))
    );
}

fn park_reader(
    engine: &Arc<Engine>,
) -> (mpsc::Sender<()>, std::thread::JoinHandle<ListDevicesResult>) {
    let (entered, at) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let engine = Arc::clone(engine);
    let reading = std::thread::spawn(move || {
        engine.list_devices_with_dv_probe(|_| {
            entered.send(()).unwrap();
            // Dropping `release` on failure also tears down the fixture.
            let _released = wait.recv();
            DvProbe::Unsupported
        })
    });
    at.recv_timeout(BOUND)
        .expect("List never entered the DV read");
    (release, reading)
}

#[test]
fn parked_inventory_read_does_not_consume_the_native_close_budget() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
    let receiver = receiver("/dev/video-inventory-parked");
    discover(&engine, &[&receiver]);
    let camera = camera_stand_in(&receiver.id, 0);
    let (release, reading) = park_reader(&engine);

    assert!(!engine.camera_held(&receiver), "inventory claimed capture");
    assert!(
        engine.kept_capture.can_open(),
        "inventory blocked capture admission"
    );
    assert!(
        engine.kept_capture.close(&camera),
        "close expired with the read still parked"
    );
    assert_eq!(camera.current_state(), gst::State::Null);
    assert!(
        engine.kept_capture.can_open(),
        "the closed camera still blocks admission"
    );

    release.send(()).unwrap();
    let inventory = reading.join().unwrap();
    assert_eq!(inventory.devices.len(), 1);
    assert_eq!(inventory.devices[0].input_id, receiver.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_reports_released_while_composed_receiver_inventory_is_parked() {
    let cameras = Cameras::new(true, source());
    let receiver = receiver(&cameras.secondary.id);
    discover(&cameras.engine, &[&cameras.primary, &receiver]);
    cameras.pipeline.set_state(gst::State::Ready).unwrap();
    let (release, reading) = park_reader(&cameras.engine);
    let (mut observer, _) = observe(&cameras.server).await;

    let mut stop = cameras.matched_stop(&mut observer).await;
    assert_eq!(
        stop.next_with_timeout(BOUND).await["result"]["outcome"],
        "released"
    );
    assert_eq!(cameras.pipeline.current_state(), gst::State::Null);

    release.send(()).unwrap();
    reading.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graph_close_waiting_on_inventory_does_not_pin_a_peer_close() {
    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
    // The old gate took `peer` first, then parked on `receiver`.
    let peer_id = "/dev/video-inventory-a-peer";
    let receiver = receiver("/dev/video-inventory-z-receiver");
    discover(&engine, &[&receiver]);
    let graph = gst::Pipeline::new();
    let peer = camera_stand_in(peer_id, 0);
    let hdmi = camera_stand_in(&receiver.id, 0);
    graph.add_many([&peer, &hdmi]).unwrap();
    graph.set_state(gst::State::Ready).unwrap();
    let independent = camera_stand_in(peer_id, 0);
    let (release_read, reading) = park_reader(&engine);
    let (native, release_null) = hold_close(&hdmi);
    let closing = {
        let (engine, graph) = (Arc::clone(&engine), graph.clone());
        std::thread::spawn(move || {
            engine
                .kept_capture
                .closing_camera_nodes(graph.upcast_ref(), |_| {
                    crate::engine::teardown::verified_null(&graph)
                })
        })
    };

    reached(
        native,
        "the graph's native NULL with the reader still parked",
    )
    .await;
    assert!(
        engine.kept_capture.close(&independent),
        "graph close pinned the peer node"
    );
    assert_eq!(independent.current_state(), gst::State::Null);
    assert_eq!(
        engine.kept_capture.read_inventory_timings(peer_id, || ()),
        None,
        "the first close must still suppress new probes on its peer node"
    );
    release_null.send(()).unwrap();
    assert!(closing.join().unwrap());
    assert_eq!(graph.current_state(), gst::State::Null);
    assert_eq!(
        engine.kept_capture.read_inventory_timings(peer_id, || ()),
        Some(())
    );

    release_read.send(()).unwrap();
    reading.join().unwrap();
}
