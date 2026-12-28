//! The engine has closed a camera that it had open through libuvc, and no stream has it now.
//! Discovery lists it again only about half a second later, maybe under another number. It is
//! plugged in all the time: `list-devices` names it, and a Start in that time can use it.

use super::super::orientation_preview::Mjpeg;
use super::change_presence::{discovery_lists, listed, rebuild, run_queued, Change};
use super::lost_together::{assert_route, check_apply, passthrough_fails, third, unplug};
use super::number_reuse::{behind, newcomer};
use super::number_taken::{
    on_air, open_cameras, oriented, same_serial, stops_sending, streaming, taker, A_NOW, T,
};
use super::*;
use crate::engine::held_devices::Closed;
use cerastream_core::preview::leg_control::PreviewCapture;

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
pub(super) fn back(id: &str, port: &str) -> DiscoveredDevice {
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
pub(super) fn no_node(id: &str) {
    let class = root().join("sys/class/video4linux");
    std::fs::remove_dir_all(class.join(id.trim_start_matches("/dev/"))).unwrap();
}

/// The record of the cameras that were closed has ended.
fn record_ends(engine: &Engine) {
    *engine.inner.lock().closed.lock() = Closed::default();
}

/// Starts `params`. If the Start waits for discovery, that lists `rows` only then, and the wait
/// outlasts the record. The answer is whether it waited.
async fn start_then_list(
    engine: &Engine,
    params: StartParams,
    rows: impl FnOnce() -> Vec<DiscoveredDevice>,
) -> bool {
    let (send, waiting) = tokio::sync::oneshot::channel();
    *engine.listing_wait.lock() = Some(send);
    let start = engine.start(params);
    tokio::pin!(start);
    let early = tokio::select! {
        reply = &mut start => Some(reply),
        _ = waiting => None,
    };
    let waited = early.is_none();
    let started = match early {
        Some(reply) => reply,
        None => {
            record_ends(engine);
            discovery_lists(engine, rows());
            start.await
        }
    };
    started.expect("the Start streams");
    waited
}

/// How discovery can have A and C back while a Start waits, and the node A has then.
const BACK: [(&str, &str); 8] = [
    ("A alone", A),
    ("A alone, under a new number", A_NOW),
    ("both", A),
    ("both, A under a new number", A_NOW),
    ("both, with traded numbers", C),
    ("both, C on A's number and A under a new one", A_NOW),
    ("C alone, on A's number", A),
    ("neither", A),
];

fn both_back(case: &str) -> Vec<DiscoveredDevice> {
    let c = |id: &str| h265_only(back(id, "7-1"));
    let a = |id: &str| back(id, "5-1");
    match case {
        "A alone" => vec![a(A)],
        "A alone, under a new number" => vec![a(A_NOW)],
        "both" => vec![a(A), c(C)],
        "both, A under a new number" => vec![c(C), a(A_NOW)],
        "both, with traded numbers" => vec![c(A), a(C)],
        "both, C on A's number and A under a new one" => vec![c(A), a(A_NOW)],
        "C alone, on A's number" => vec![c(A)],
        _ => vec![],
    }
}

/// A stream of A, with C as its backup, that ends long after its Start. Discovery has neither
/// camera back yet.
async fn stopped(fixture: &Fixture) -> Arc<Engine> {
    let engine = streaming(fixture, None, true).await;
    discovery_lists(&engine, vec![]);
    record_ends(&engine);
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
    for (case, node) in BACK {
        let fixture = Fixture::new();
        let engine = stopped(&fixture).await;
        no_node(A);
        no_node(C);
        let waited = start_then_list(&engine, request(None), || both_back(case)).await;
        assert!(waited, "{case}");
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
        assert_eq!(open_ports(&engine), PORTS, "{case}");
        assert_eq!(sorted(&engine), [A, C], "{case}");
        let path = {
            let inner = engine.inner.lock();
            let cameras = &inner.session.as_ref().unwrap().cameras;
            cameras.place(A).unwrap().camera().unwrap().path.clone()
        };
        assert_eq!(path.as_deref(), Some(node), "{case}: the node it has now");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The same with an orientation, which is prepared for the camera before the stream opens it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_a_stop_turns_the_camera_it_names() {
    if !in_own_process(
        module_path!(),
        "a_start_right_after_a_stop_turns_the_camera_it_names",
    ) {
        return;
    }
    let landscape = Some(cerastream_ipc::messages::SourceOrientation::Landscape);
    let owner = |engine: &Engine| {
        let params = engine.inner.lock().current_params.clone();
        params.unwrap().orientation_owner.expect("a turned camera")
    };
    for (case, _) in BACK {
        let fixture = Fixture::new();
        let engine = oriented(&fixture, landscape).await;
        let before = owner(&engine);
        discovery_lists(&engine, vec![]);
        record_ends(&engine);
        engine.stop(None).await.expect("the stream stops");
        no_node(A);
        no_node(C);
        let mut params = request(None);
        params.source_orientation = landscape;
        start_then_list(&engine, params, || both_back(case)).await;
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
        assert_eq!(owner(&engine), before, "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Another camera got A's number while A was live. Right after the Stop both are listed as they
/// were, and a Start opens the one it names, with the other as its backup. It waits for A's new
/// number, but not for ever. The other one's name is still good once discovery has A back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_a_stop_does_not_take_another_camera_for_the_closed_one() {
    if !in_own_process(
        module_path!(),
        "a_start_right_after_a_stop_does_not_take_another_camera_for_the_closed_one",
    ) {
        return;
    }
    for kind in ["a new camera", "one that reports nothing"] {
        for (picks_a, a_is_back) in [
            (true, "during the wait"),
            (true, "never"),
            (false, "never"),
            (false, "before the Start"),
        ] {
            let case = format!("{kind}, picks A: {picks_a}, A is back {a_is_back}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, false).await;
            let other = newcomer(kind);
            discovery_lists(&engine, vec![other.clone()]);
            record_ends(&engine);
            let live = sorted(&engine);
            engine.stop(None).await.expect("the stream stops");
            assert_eq!(sorted(&engine), live, "{case}");
            assert_eq!((live.len(), live[0].as_str()), (2, A), "{case}");
            let relisted = vec![other.clone(), back(A_NOW, "5-1")];
            if a_is_back == "before the Start" {
                discovery_lists(&engine, relisted.clone());
                assert_eq!(sorted(&engine), [A, A_NOW], "{case}");
            }
            let id = if picks_a { A } else { live[1].as_str() };
            let mut params = request(None);
            params.input_id = Some(id.into());
            let during = a_is_back == "during the wait";
            let rows = || if during { relisted } else { vec![other] };
            let waited = start_then_list(&engine, params, rows).await;
            assert_eq!(waited, picks_a, "{case}: it waits for A only");
            let port = if picks_a { "5-1" } else { T };
            assert_eq!(on_air(&engine), (id.into(), port.into()), "{case}");
            assert_eq!(open_ports(&engine), ["usb:5-1", "usb:8-1"], "{case}");
            assert_eq!(listed(&engine).len(), 2, "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// Another camera got A's number while A was live. The preview of A, open since before the Stop
/// or opened right after it, shows A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_right_after_a_stop_shows_the_closed_camera() {
    if !in_own_process(
        module_path!(),
        "a_preview_right_after_a_stop_shows_the_closed_camera",
    ) {
        return;
    }
    for open_before in [true, false] {
        let fixture = Fixture::new();
        let engine = Arc::new(engine_with(&fixture, vec![bench(fixture.root())]));
        engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
        let preview = |id: &str| engine.preview_leg.activate(Some(id));
        if open_before {
            assert_eq!(preview(A), PreviewActivation::Active);
        }
        engine.start(request(None)).await.expect("A streams");
        let other = taker(&["video/x-h264", "video/x-h265"]);
        discovery_lists(&engine, vec![other]);
        record_ends(&engine);
        let name = sorted(&engine).pop().unwrap();
        let before = opened_ports().len();
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(preview(A), PreviewActivation::Active, "{open_before}");
        assert_eq!(opened_ports()[before..], [Some("5-1")], "{open_before}");
        // The preview closes a camera too.
        assert_eq!(preview(&name), PreviewActivation::Active, "{open_before}");
        assert_eq!(preview(A), PreviewActivation::Active, "{open_before}");
        let ports = [Some("5-1"), Some(T), Some("5-1")];
        assert_eq!(opened_ports()[before..], ports, "{open_before}");
        engine.preview_leg.deactivate();
    }
}

/// An MJPEG preview opens a node, and right after a Stop the node of A's number can be the other
/// camera's. The preview of A never shows that one, and works once discovery has A back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mjpeg_preview_right_after_a_stop_never_shows_another_camera() {
    if !in_own_process(
        module_path!(),
        "an_mjpeg_preview_right_after_a_stop_never_shows_another_camera",
    ) {
        return;
    }
    gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, Mjpeg::static_type()).unwrap();
    let decoder = gst::ElementFactory::find("jpegdec").unwrap();
    decoder.set_rank(gst::Rank::PRIMARY);
    let both_formats = |camera: DiscoveredDevice| {
        let entry = |format: &str| CapsEntry::new(format).dims(1920, 1080).framerate("30/1");
        let entries = ["video/x-h264", "image/jpeg"].map(entry).to_vec();
        camera
            .with_caps(CapsSummary::from_entries(&entries))
            .with_caps_entries(entries)
    };
    let fixture = Fixture::new();
    let cameras = vec![both_formats(bench(fixture.root()))];
    let engine = Arc::new(engine_with(&fixture, cameras));
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    std::fs::create_dir_all(root().join("dev")).unwrap();
    for node in ["video2", "video4"] {
        std::os::unix::fs::symlink("/dev/null", root().join("dev").join(node)).unwrap();
    }
    let control = engine.preview_leg_control();
    let preview = |id: &str| {
        let settings = PreviewCapture {
            input_mode: Some("mjpeg".into()),
            resolution: Some("1920x1080".into()),
            framerate: Some(30.0),
            ..PreviewCapture::default()
        };
        control.open_preview(Some(id), settings, true)
    };
    assert_eq!(preview(A), Some(PreviewActivation::Active), "its own node");
    engine.preview_leg.deactivate();

    engine.start(request(None)).await.expect("A streams");
    let other = taker(&["image/jpeg"]);
    discovery_lists(&engine, vec![other.clone()]);
    record_ends(&engine);
    engine.stop(None).await.expect("the stream stops");
    assert!(sorted(&engine).contains(&A.to_string()), "A is listed");
    let refused = PreviewActivation::Failed(PreviewSourceFailure::SourceUnavailable);
    assert_eq!(preview(A), Some(refused), "the node is the other camera's");

    discovery_lists(&engine, vec![other, both_formats(back(A_NOW, "5-1"))]);
    assert_eq!(preview(A_NOW), Some(PreviewActivation::Active), "A is back");
    engine.preview_leg.deactivate();
}

/// A is in the preview when an MJPEG camera gets its number. The operator picks that one, which
/// moves the preview, and presses Start. Discovery has A back by then, and the other camera
/// under the number alone. The name it was picked by is still good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_picked_in_the_preview_starts_by_its_listed_name() {
    if !in_own_process(
        module_path!(),
        "a_camera_picked_in_the_preview_starts_by_its_listed_name",
    ) {
        return;
    }
    gst::Element::register(None, "v4l2src", gst::Rank::PRIMARY, Mjpeg::static_type()).unwrap();
    let decoder = gst::ElementFactory::find("jpegdec").unwrap();
    decoder.set_rank(gst::Rank::PRIMARY);
    let fixture = Fixture::new();
    let engine = Arc::new(engine_with(&fixture, vec![bench(fixture.root())]));
    engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
    let preview = engine.preview_leg.activate(Some(A));
    assert_eq!(preview, PreviewActivation::Active);
    let other = taker(&["image/jpeg"]);
    std::fs::create_dir_all(root().join("dev")).unwrap();
    std::os::unix::fs::symlink("/dev/null", root().join("dev/video2")).unwrap();
    let class = root().join("sys/class/video4linux/video2");
    std::fs::write(class.join("dev"), "1:3\n").unwrap();
    discovery_lists(&engine, vec![other.clone()]);
    let name = sorted(&engine).pop().unwrap();
    assert_eq!(sorted(&engine), [A, &name]);
    let settings = PreviewCapture {
        input_mode: Some("mjpeg".into()),
        resolution: Some("1920x1080".into()),
        framerate: Some(30.0),
        ..PreviewCapture::default()
    };
    let control = engine.preview_leg_control();
    let moved = control.open_preview(Some(&name), settings, true);
    assert_eq!(moved, Some(PreviewActivation::Active));
    discovery_lists(&engine, vec![other, back(A_NOW, "5-1")]);

    let mut params = request(None);
    params.input_id = Some(name.clone());
    params.pipeline = "usb_mjpeg".into();
    let started = engine.start(params).await;
    started.expect("the Start streams the picked camera");
    assert_eq!(active_input(&engine), Some(name.clone()));
    let open = behind(&engine);
    assert!(open.contains(&(name, format!("usb:{T}"))), "{open:?}");
    assert_eq!(open_ports(&engine), ["usb:5-1"], "the backup is open once");
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// The preview of A ends, and A comes back under a new number, as another camera has its own.
/// A Start in that moment has both cameras, and has each of them open once. Discovery can still
/// have the row of the one that the preview has just opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_right_after_a_preview_opens_each_camera_once() {
    if !in_own_process(
        module_path!(),
        "a_start_right_after_a_preview_opens_each_camera_once",
    ) {
        return;
    }
    for (picks_the_other, late) in [(false, false), (true, false), (true, true)] {
        let case = format!("picks the other: {picks_the_other}, late: {late}");
        let fixture = Fixture::new();
        let engine = Arc::new(engine_with(&fixture, vec![bench(fixture.root())]));
        engine.set_preview_publisher(tokio::sync::broadcast::channel(16).0);
        let preview = |id: &str| engine.preview_leg.activate(Some(id));
        assert_eq!(preview(A), PreviewActivation::Active);
        let other = taker(&["video/x-h264", "video/x-h265"]);
        discovery_lists(&engine, vec![other.clone()]);
        let mut params = request(None);
        let mut rows = vec![back(A_NOW, "5-1")];
        if picks_the_other {
            let name = sorted(&engine).pop().unwrap();
            assert_eq!(preview(&name), PreviewActivation::Active);
            if late {
                rows = vec![other];
            }
            params.input_id = Some(name);
        } else {
            engine.preview_leg.deactivate();
            rows.push(other);
            params.input_id = Some(A_NOW.into());
        }
        discovery_lists(&engine, rows);
        assert_eq!(sorted(&engine).len(), 2, "{case}: {:?}", sorted(&engine));
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams the picked camera");
        assert_eq!(active_input(&engine), params.input_id, "{case}");
        let port = if picks_the_other { T } else { "5-1" };
        assert_eq!(on_air(&engine).1, port, "{case}");
        let open = ["usb:5-1", "usb:8-1"];
        assert_eq!(open_ports(&engine), open, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Several restarts in a row, with streams so short that the record of their Start still counts.
/// Each Start waits for A, and C comes back meanwhile under another number. It is there once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_restarts_have_each_camera_once() {
    if !in_own_process(module_path!(), "quick_restarts_have_each_camera_once") {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    for number in ["/dev/video5", "/dev/video6", "/dev/video7"] {
        discovery_lists(&engine, vec![]);
        engine.stop(None).await.expect("the stream stops");
        let names = sorted(&engine);
        assert_eq!(names.len(), 2, "{number}: {names:?}");
        let (send, asked) = tokio::sync::oneshot::channel();
        *engine.listing_wait.lock() = Some(send);
        let returned = async {
            asked.await.expect("the Start waits for A");
            let c = h265_only(back(number, "7-1"));
            discovery_lists(&engine, vec![back(A, "5-1"), c]);
        };
        let (started, ()) = tokio::join!(engine.start(request(None)), returned);
        started.expect("A streams");
        assert_eq!(open_ports(&engine), PORTS, "{number}");
        assert!(waiting(&engine).0.is_empty(), "{number}");
    }
    engine.stop(None).await.expect("the stream stops");
}

/// A drops out, and the engine fails to open it under its number. It has reset itself, and is back
/// on air under a new number. The stream stops right after that, and the kernel gives A its old
/// number again. It is listed once, and a Start waits for no camera under the other number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_reset_itself_before_a_stop_is_there_once() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_reset_itself_before_a_stop_is_there_once",
    ) {
        return;
    }
    let cases = [false, true].into_iter().flat_map(|backup| {
        let cases = [None, Some("on")].into_iter();
        cases.flat_map(move |passthrough| [1, 2, 4].map(|after| (backup, passthrough, after)))
    });
    // Three seconds after a try the engine forgets it.
    for (backup, passthrough, after) in cases {
        for number in [A, A_NOW, "/dev/video7"] {
            let case = format!("backup {backup}, {passthrough:?}, {after} s, back as {number}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, backup).await;
            let now = rebind_clock(&engine);
            a_leaves_the_bus();
            stops_sending(&engine, A);
            discovery_lists(&engine, vec![back(A, "5-1")]);
            let tried = opened_ports().len();
            for _ in 0..2 {
                recovery_pass(&engine);
                *now.lock() += Duration::from_secs(1);
            }
            assert!(opened_ports().len() > tried, "{case}: A was tried again");
            unplug_a();
            plug("5-1", "5", "9", SERIAL, false);
            discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
            recovery_pass(&engine);
            // The backup stays on air until A has been back for a while.
            let is_a = |own: &String| own == PORTS[0];
            assert!(open_ports(&engine).iter().any(is_a), "{case}");
            *now.lock() += Duration::from_secs(after - 1);
            engine.stop(None).await.expect("the stream stops");

            let mut rows = vec![back(number, "5-1")];
            rows.extend(backup.then(|| h265_only(back(C, "7-1"))));
            let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
            discovery_lists(&engine, rows);
            assert_eq!(sorted(&engine).len(), ids.len(), "{case}: {ids:?}");
            let mut params = request(passthrough);
            params.input_id = Some(number.into());
            engine.start(params).await.expect("the Start streams A");
            discovery_lists(&engine, vec![]);
            assert_eq!(on_air(&engine).1, "5-1", "{case}");
            assert!(waiting(&engine).0.is_empty(), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The passed through camera resets itself and is back under a new number, and passthrough comes back
/// under its old name. A settings change closes and opens it once more. After a Stop it is there once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_through_camera_that_reset_itself_is_listed_once_after_a_stop() {
    if !in_own_process(
        module_path!(),
        "a_passed_through_camera_that_reset_itself_is_listed_once_after_a_stop",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, Some("on"), true).await;
    let c = || h265_only(back(C, "7-1"));
    discovery_lists(&engine, vec![c(), back(A, "5-1")]);
    a_leaves_the_bus();
    passthrough_fails(&engine).await;
    recovery_pass(&engine);
    unplug_a();
    plug("5-1", "5", "9", SERIAL, false);
    discovery_lists(&engine, vec![back(A_NOW, "5-1")]);
    recovery_pass(&engine);
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert_eq!(on_air(&engine), (A.into(), "5-1".into()));
    assert_eq!(open_ports(&engine).len(), 1, "it is passed through again");
    discovery_lists(&engine, vec![c()]);
    rebuild(&engine, Change::Apply).await;
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(sorted(&engine), [A, C]);
}

/// A camera of another model comes back from a quick restart under another number, and keeps its
/// name. It is passed through, with A beside it. A new camera with A's serial gets the number that
/// is the name of the open one. All three are listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_of_a_backup_is_listed_while_another_model_is_passed_through() {
    if !in_own_process(
        module_path!(),
        "a_twin_of_a_backup_is_listed_while_another_model_is_passed_through",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let cameras = vec![bench(fixture.root()), third(A_NOW, "6")];
    let renumbered = DiscoveredDevice {
        id: "/dev/video8".into(),
        path: Some("/dev/video8".into()),
        ..cameras[1].clone()
    };
    let engine = Arc::new(engine_with(&fixture, cameras));
    let mut params = request(Some("on"));
    params.input_id = Some(A_NOW.into());
    params.resolution = Some("1920x1080".into());
    params.framerate = Some(30.0);
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams the other model");
    engine.stop(None).await.expect("the stream stops");
    discovery_lists(&engine, vec![]);
    let rows = || vec![back(A, "5-1"), renumbered];
    assert!(start_then_list(&engine, params.clone(), rows).await);
    engine.force_known_good(params);
    let change = serde_json::json!({ "resolution": "852x480" });
    let change = engine.change_config(serde_json::from_value(change).unwrap());
    change.await.expect("the change runs");
    assert_eq!(open_ports(&engine), ["usb:8-1"], "it is passed through");

    plug("6-1", "6", "9", SERIAL, false);
    let rows = vec![back(A, "5-1"), same_serial(A_NOW, "6-1")];
    discovery_lists(&engine, rows);
    let rows = engine.present_devices().into_iter();
    let mut ports: Vec<_> = rows.filter_map(|row| row.physical_group_id).collect();
    ports.sort();
    assert_eq!(ports, ["usb:5-1", "usb:6-1", "usb:8-1"]);
    engine.stop(None).await.expect("the stream stops");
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
    record_ends(&engine);
    engine.stop(None).await.expect("the stream stops");
    assert_eq!(sorted(&engine), all, "just closed");

    let rows = || vec![microphone, back(A, "5-1")];
    let waited = start_then_list(&engine, request(None), rows).await;
    assert!(waited, "it waits for the camera");
    assert_eq!(on_air(&engine), (A.into(), "5-1".into()));
    assert_eq!(open_ports(&engine), PORTS);
    engine.stop(None).await.expect("the stream stops");
}

/// Two backups report one serial. One is unplugged or replugged just before the Start, so discovery
/// still lists it as it was. The other one is open all the same, and this one once it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_unplugged_just_before_a_start_keeps_no_other_one_closed() {
    if !in_own_process(
        module_path!(),
        "a_backup_unplugged_just_before_a_start_keeps_no_other_one_closed",
    ) {
        return;
    }
    let places = ["7-1", "9-1"].into_iter();
    let places = places.flat_map(|port| [C, "/dev/video5"].map(|number| (port, number)));
    for (port, number) in places {
        for replugged in [false, true] {
            let case = format!("replugged: {replugged}, back at {port} as {number}");
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            plug("7-1", "7", "3", SERIAL, false);
            plug("6-1", "6", "8", SERIAL, false);
            let cameras = vec![a, same_serial(C, "7-1"), same_serial(A_NOW, "6-1")];
            let engine = Arc::new(engine_with(&fixture, cameras));
            unplug("7-1");
            let plugged_in = || plug(port, &port[..1], "9", SERIAL, false);
            if replugged {
                plugged_in();
            }
            let started = engine.start(request(None)).await;
            started.expect("the Start streams A");
            let open = open_ports(&engine);
            assert!(open.contains(&"usb:6-1".into()), "{case}: {open:?}");

            if !replugged {
                plugged_in();
            }
            let is_open = open.contains(&format!("usb:{port}"));
            let row = (!is_open).then(|| same_serial(number, port));
            discovery_lists(&engine, row.into_iter().collect());
            // After a failed try the engine waits for up to half a minute.
            let now = rebind_clock(&engine);
            for _ in 0..12 {
                recovery_pass(&engine);
                *now.lock() += Duration::from_secs(5);
            }
            assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
            assert_eq!(open_ports(&engine).len(), 3, "{case}");
            assert!(waiting(&engine).0.is_empty(), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A is passed through right after a Stop. C hangs, still plugged in and without a node, and a camera
/// of another model has its number. The engine closed C a moment ago, so both are listed. A change that
/// ends passthrough opens the new one, and waits for C.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_opens_the_camera_that_has_the_number_of_a_closed_one() {
    use crate::engine::SessionMode::{Passthrough, Transcode};
    use cerastream_ipc::messages::ConfigChangePhase::Applied;

    if !in_own_process(
        module_path!(),
        "a_change_opens_the_camera_that_has_the_number_of_a_closed_one",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, Some("on"), true).await;
        // This record does not end during the test.
        *engine.inner.lock().closed.lock() = Closed::new(vec![back(C, "7-1")]);
        a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        no_node(C);
        discovery_lists(&engine, vec![third(C, "6")]);
        recovery_pass(&engine);
        if matches!(change, Change::Automatic) {
            a_leaves_the_bus();
            passthrough_fails(&engine).await;
        } else {
            assert_route(&engine, Passthrough, (A, "5-1"));
            let vertical = serde_json::json!({ "picture_shape": "vertical" });
            check_apply(&engine, vertical, Applied).await;
            assert_route(&engine, Transcode, (A, "5-1"));
        }
        let open = open_ports(&engine);
        assert!(open.contains(&"usb:8-1".into()), "{change:?}: {open:?}");
        engine.stop(None).await.expect("the stream stops");
    }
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

/// A Start opens each camera once to check it, long before the stream has it. The spare is
/// another camera, or the pick is the second input of one USB device.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cameras_stay_listed_through_a_start_that_fails() {
    if !in_own_process(
        module_path!(),
        "cameras_stay_listed_through_a_start_that_fails",
    ) {
        return;
    }
    for one_device in [false, true] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let (pick, cameras) = if one_device {
            (A_NOW, vec![a, back(A_NOW, "5-1")])
        } else {
            (A, vec![a, h265_camera()])
        };
        let mut ids: Vec<_> = cameras.iter().map(|camera| camera.id.clone()).collect();
        ids.sort();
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
        let mut params = request(None);
        params.input_id = Some(pick.into());
        let refused = engine.start(params).await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(*seen.lock(), ids, "while the Start connects");
        assert_eq!(sorted(&engine), ids, "after it failed");
    }
}
