//! The engine has closed a camera that it had open through libuvc, and no stream has it now.
//! Discovery lists it again only about half a second later, maybe under another number. It is
//! plugged in all the time: `list-devices` names it, and a Start in that time can use it.

use super::change_presence::{discovery_lists, listed};
use super::number_taken::{on_air, open_cameras, streaming, taker, A_NOW, T};
use super::*;
use crate::engine::held_devices::Closed;

const PORTS: [&str; 2] = ["usb:5-1", "usb:7-1"];

fn sorted(engine: &Engine) -> Vec<String> {
    let mut cameras = listed(engine);
    cameras.sort();
    cameras
}

/// A request for A.
fn request(passthrough: Option<&str>) -> StartParams {
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    params
}

/// The camera at `port` as discovery lists it once it has it back, under `id`.
fn back(id: &str, port: &str) -> DiscoveredDevice {
    let usb = format!("sys/devices/usb{}/{port}/{port}:1.0", &port[..1]);
    let own = if port == "5-1" { "video2" } else { "video3" };
    DiscoveredDevice {
        serial: Some(format!("UVC_Camera_{own}")),
        ..discovered(id, port, &root().join(usb))
    }
}

/// The USB ports of the cameras the stream has open.
fn open_ports(engine: &Engine) -> Vec<String> {
    let mut ports: Vec<_> = open_cameras(engine)
        .into_iter()
        .map(|(_, port)| port.unwrap())
        .collect();
    ports.sort();
    ports
}

/// The kernel has not given `id` its node back yet.
fn no_node(id: &str) {
    let class = root().join("sys/class/video4linux");
    std::fs::remove_dir_all(class.join(id.trim_start_matches("/dev/"))).unwrap();
}

/// A stream of A, with C as its backup, that ends long after its Start. Discovery has neither
/// camera back yet.
async fn stopped(fixture: &Fixture) -> Arc<Engine> {
    let engine = streaming(fixture, None, true).await;
    discovery_lists(&engine, vec![]);
    engine.inner.lock().closed = Closed::default();
    engine.stop(None).await.expect("the stream stops");
    engine
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cameras_stay_listed_after_a_stop_until_discovery_has_them_back() {
    if !in_own_process(
        module_path!(),
        "cameras_stay_listed_after_a_stop_until_discovery_has_them_back",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = stopped(&fixture).await;
    assert_eq!(sorted(&engine), [A, C], "both are plugged in");
    discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
    assert_eq!(sorted(&engine), [C, A_NOW], "A has its new number only");
    discovery_lists(&engine, vec![]);
    unplug_c();
    assert_eq!(sorted(&engine), [A], "C is unplugged");
}

/// A profile change is a Stop and a Start. Discovery has A back first, under its own number or
/// a new one, or it has none back, and the kernel has given no node back yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_a_stop_has_every_camera_again() {
    if !in_own_process(
        module_path!(),
        "a_start_right_after_a_stop_has_every_camera_again",
    ) {
        return;
    }
    for back_as in [Some(A), Some(A_NOW), None] {
        let fixture = Fixture::new();
        let engine = stopped(&fixture).await;
        no_node(C);
        if back_as != Some(A) {
            no_node(A);
        }
        let (send, waiting) = tokio::sync::oneshot::channel();
        *engine.listing_wait.lock() = Some(send);
        let start = engine.start(request(None));
        tokio::pin!(start);
        let early = tokio::select! {
            reply = &mut start => Some(reply),
            _ = waiting => None,
        };
        assert!(early.is_none(), "{back_as:?}: {early:?}");
        // The wait outlasts the record.
        engine.inner.lock().closed = Closed::default();
        if let Some(id) = back_as {
            discovery_lists(&engine, vec![back(id, "5-1")]);
        }
        let started = start.await;
        started.unwrap_or_else(|error| panic!("{back_as:?}: {error:?}"));
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{back_as:?}");
        assert_eq!(open_ports(&engine), PORTS, "{back_as:?}");
        let path = {
            let inner = engine.inner.lock();
            let context = inner.session.as_ref().unwrap().rebind.as_ref();
            context.unwrap().known[A].path.clone()
        };
        assert_eq!(path.as_deref(), back_as.or(Some(A)), "the node it has now");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Another camera got A's number while A was live. Right after the Stop both are listed as they
/// were, and a Start opens the one it names. It waits for A's new number, but not for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_a_stop_does_not_take_another_camera_for_the_closed_one() {
    if !in_own_process(
        module_path!(),
        "a_start_right_after_a_stop_does_not_take_another_camera_for_the_closed_one",
    ) {
        return;
    }
    for (picks_a, relisted) in [(true, true), (true, false), (false, false)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, false).await;
        let other = taker(&["video/x-h264", "video/x-h265"]);
        discovery_lists(&engine, vec![other.clone()]);
        engine.inner.lock().closed = Closed::default();
        let live = sorted(&engine);
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(sorted(&engine), live);
        assert_eq!((live.len(), live[0].as_str()), (2, A));
        let (id, port) = if picks_a {
            (A.to_string(), "5-1")
        } else {
            (live[1].clone(), T)
        };
        let mut params = request(None);
        params.input_id = Some(id.clone());
        let (send, waiting) = tokio::sync::oneshot::channel();
        *engine.listing_wait.lock() = Some(send);
        let start = engine.start(params);
        tokio::pin!(start);
        let early = tokio::select! {
            reply = &mut start => Some(reply),
            _ = waiting => None,
        };
        assert_eq!(early.is_none(), picks_a, "{id}: it waits for A only");
        if relisted {
            discovery_lists(&engine, vec![other, back(A_NOW, "5-1")]);
        }
        let started = match early {
            Some(reply) => reply,
            None => start.await,
        };
        started.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        assert_eq!(on_air(&engine), (id, port.into()));
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The preview has C open, so discovery lists A alone.
fn previewing_c(fixture: &Fixture) -> Engine {
    let a = bench(fixture.root());
    let c = discovered(C, "7-1", &plug("7-1", "7", "3", "Z9Y8X7W6V5", false));
    let engine = engine_with(fixture, vec![a.clone(), c]);
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    let preview = engine.preview_leg.activate(Some(C));
    assert_eq!(preview, PreviewActivation::Active);
    discovery_lists(&engine, vec![a]);
    engine
}

/// The preview closes its camera, and nothing else has it open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_previewed_camera_is_there_for_a_start_that_ends_the_preview() {
    if !in_own_process(
        module_path!(),
        "a_previewed_camera_is_there_for_a_start_that_ends_the_preview",
    ) {
        return;
    }
    for closed_first in [false, true] {
        let fixture = Fixture::new();
        let engine = previewing_c(&fixture);
        if closed_first {
            engine.preview_leg.deactivate();
            assert_eq!(sorted(&engine), [A, C]);
        }
        engine
            .start(request(None))
            .await
            .expect("the Start streams A");
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()));
        assert_eq!(open_ports(&engine), PORTS, "closed first: {closed_first}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A passthrough Start ends the preview of another camera and has no use for that one. It is
/// still plugged in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_previewed_camera_the_stream_does_not_need_stays_listed() {
    if !in_own_process(
        module_path!(),
        "a_previewed_camera_the_stream_does_not_need_stays_listed",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = previewing_c(&fixture);
    let started = engine.start(request(Some("on"))).await;
    started.expect("the Start streams A");
    assert_eq!(open_ports(&engine), ["usb:5-1"]);
    assert_eq!(sorted(&engine), [A, C]);
    unplug_c();
    assert_eq!(sorted(&engine), [A]);
    engine.stop(None).await.expect("the stream stops");
}

/// A's microphone is on A's USB port and reports A's model. It is never gone from discovery,
/// and is not A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cameras_microphone_is_not_taken_for_the_camera() {
    if !in_own_process(
        module_path!(),
        "a_cameras_microphone_is_not_taken_for_the_camera",
    ) {
        return;
    }
    let mut microphone = DiscoveredDevice::new(DeviceKind::Audio, "Osmo", None, None);
    microphone.id = "hw:CARD=Osmo".into();
    microphone.physical_group_id = Some("usb:5-1".into());
    microphone.platform_hints.vendor_id = Some("2ca3".into());
    microphone.platform_hints.product_id = Some("0023".into());
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    discovery_lists(&engine, vec![microphone.clone()]);
    let all = [A, C, microphone.id.as_str()];
    assert_eq!(sorted(&engine), all, "live");
    engine.inner.lock().closed = Closed::default();
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(sorted(&engine), all, "just closed");

    let (send, waiting) = tokio::sync::oneshot::channel();
    *engine.listing_wait.lock() = Some(send);
    let start = engine.start(request(None));
    tokio::pin!(start);
    let early = tokio::select! {
        reply = &mut start => Some(reply),
        _ = waiting => None,
    };
    assert!(early.is_none(), "it waits for the camera: {early:?}");
    discovery_lists(&engine, vec![microphone, back(A, "5-1")]);
    start.await.expect("the Start streams A");
    assert_eq!(on_air(&engine), (A.into(), "5-1".into()));
    assert_eq!(open_ports(&engine), PORTS);
    engine.stop(None).await.expect("the stream stops");
}

/// The transport cannot connect.
struct Refusing;
impl Transport for Refusing {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        run_hook(|bus| bus.on_connect.take());
        Err(TransportError::NotConnected)
    }
    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {}
}

/// A Start opens each camera once to check it, long before the stream has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cameras_stay_listed_through_a_start_that_fails() {
    if !in_own_process(
        module_path!(),
        "cameras_stay_listed_through_a_start_that_fails",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let cameras = vec![bench(fixture.root()), h265_camera()];
    let mut engine = engine_with(&fixture, cameras);
    fixture.set_transport(&mut engine, Arc::new(Refusing));
    let engine = Arc::new(engine);
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new({
        let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
        move || {
            discovery_lists(&engine, vec![]);
            *seen.lock() = sorted(&engine);
        }
    }));
    let refused = engine.start(request(None)).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(*seen.lock(), [A, C], "while the Start connects");
    assert_eq!(sorted(&engine), [A, C], "after it failed");
}
