//! Another camera has the number of the one on air: its node is gone while the engine has
//! it open, so the kernel gave that number to the next camera plugged in. Whatever graph
//! replaces the live one still opens the camera that was on air, and nothing puts the other
//! one in its place while it is plugged in.

use super::change_presence::{discovery_lists, rebuild, run_queued, Change};
use super::lost_together::settle;
use super::*;

pub(in crate::engine::tests) const T: &str = "8-1";
/// A's node once the engine has closed A: its own number is taken.
pub(super) const A_NOW: &str = "/dev/video4";
const TWIN: &str = "/dev/video5";

/// The other camera, at 8-1 under A's number, with the formats discovery has read so far.
pub(in crate::engine::tests) fn taker(formats: &[&str]) -> DiscoveredDevice {
    let entry = |format: &&str| CapsEntry::new(format).dims(1920, 1080).framerate("30/1");
    let entries: Vec<CapsEntry> = formats.iter().map(entry).collect();
    let mut camera = discovered(A, T, &plug(T, "8", "6", "K1L2M3N4O5", false));
    camera.serial = Some("UVC_Camera_taker".into());
    camera
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries)
}

/// A as discovery lists it once the engine has closed it.
fn a_renumbered() -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some("UVC_Camera_video2".into()),
        ..discovered(A_NOW, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"))
    }
}

/// A stream of A, passed through or encoded, with C as its backup if `spare`.
pub(super) async fn streaming(
    fixture: &Fixture,
    passthrough: Option<&str>,
    spare: bool,
) -> Arc<Engine> {
    let mut cameras = vec![bench(fixture.root())];
    if spare {
        cameras.push(h265_camera());
    }
    let engine = Arc::new(engine_with(fixture, cameras));
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    engine
}

/// The same with the backup, asking A for `orientation`.
pub(super) async fn oriented(
    fixture: &Fixture,
    orientation: Option<cerastream_ipc::messages::SourceOrientation>,
) -> Arc<Engine> {
    let cameras = vec![bench(fixture.root()), h265_camera()];
    let engine = Arc::new(engine_with(fixture, cameras));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    params.source_orientation = orientation;
    let started = engine.start(params).await;
    started.expect("the Start streams A");
    let running = engine.inner.lock().current_params.clone().unwrap();
    engine.force_known_good(running);
    engine
}

/// The cameras the live stream has open, each with its number and USB port.
pub(super) fn open_cameras(engine: &Engine) -> Vec<(String, Option<String>)> {
    let inner = engine.inner.lock();
    let cameras = inner.session.as_ref().unwrap().held_devices().into_iter();
    cameras
        .map(|camera| (camera.id, camera.physical_group_id))
        .collect()
}

/// The number and USB port of the camera on air.
pub(super) fn on_air(engine: &Engine) -> (String, String) {
    let active = active_input(engine).unwrap();
    let mut open = open_cameras(engine).into_iter();
    let (id, port) = open.find(|(id, _)| *id == active).expect("a USB camera");
    (id, port.unwrap().trim_start_matches("usb:").to_string())
}

pub(super) fn stops_sending(engine: &Engine, id: &str) {
    let source = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        let leg = legs.iter().find(|leg| leg.id == id).expect("a live leg");
        leg.elements[0].clone()
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
}

/// A stops sending while plugged in, and the backup goes on air.
fn lose_a(engine: &Engine) {
    stops_sending(engine, A);
    assert_eq!(active_input(engine).as_deref(), Some(C));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_reopens_the_live_camera_when_another_has_its_number() {
    if !in_own_process(
        module_path!(),
        "a_rebuild_reopens_the_live_camera_when_another_has_its_number",
    ) {
        return;
    }
    let read: [&[&str]; 3] = [&["video/x-h264", "video/x-h265"], &["image/jpeg"], &[]];
    for passthrough in [None, Some("on")] {
        for change in [Change::Apply, Change::Automatic] {
            for formats in read {
                let case = format!("passthrough {passthrough:?}, {change:?}, {formats:?}");
                let fixture = Fixture::new();
                let engine = streaming(&fixture, passthrough, false).await;
                let other = taker(formats);
                discovery_lists(&engine, vec![other.clone()]);
                on_close(opened_ports().len() - 1, {
                    let engine = Arc::clone(&engine);
                    move || discovery_lists(&engine, vec![other, a_renumbered()])
                });
                let opens = opened_ports().len();
                rebuild(&engine, change).await;
                let reopened = &opened_ports()[opens..];
                // The other one is a backup, unless A is passed through.
                let is_backup = passthrough.is_none() && formats.contains(&"video/x-h264");
                assert!(reopened.contains(&Some("5-1")), "{case}");
                assert_eq!(reopened.contains(&Some(T)), is_backup, "{case}");
                assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
                let mut open = open_cameras(&engine);
                assert_eq!(open.len(), if is_backup { 2 } else { 1 }, "{case}");
                open.retain(|(id, _)| id == A);
                let a = (A.to_string(), Some("usb:5-1".to_string()));
                assert_eq!(open, [a], "{case}");
                // Here one that sends JPEG has no node to open, so the stream waits for it.
                let waits = waiting(&engine).0;
                let jpeg = passthrough.is_none() && formats.contains(&"image/jpeg");
                assert_eq!(waits.len(), usize::from(jpeg), "{case}: {waits:?}");
                assert!(waits.iter().all(|id| id != A), "{case}: {waits:?}");
                engine.stop(None).await.expect("the stream stops");
            }
        }
    }
}

/// Naming A's number, resizing and undoing a failed resize all keep A on air.
/// The camera that has the number now is a backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_and_its_rollback_keep_the_live_camera() {
    use cerastream_ipc::messages::ConfigChangePhase::{Applied, Reverted};

    if !in_own_process(
        module_path!(),
        "an_apply_and_its_rollback_keep_the_live_camera",
    ) {
        return;
    }
    for (apply, phase, opens) in [
        (
            serde_json::json!({"input_id": A, "framerate": 30}),
            Applied,
            4,
        ),
        (serde_json::json!({"resolution": "1280x720"}), Reverted, 5),
        (serde_json::json!({"resolution": "1280x720"}), Applied, 4),
    ] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, false).await;
        discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
        change_on_a(&engine, apply.clone(), phase).await;
        let (own, others): (Vec<_>, Vec<_>) = opened_ports()
            .into_iter()
            .partition(|port| *port == Some("5-1"));
        assert_eq!(
            (on_air(&engine), own),
            ((A.into(), "5-1".into()), vec![Some("5-1"); opens]),
            "{apply}: {phase:?}"
        );
        assert!(others.contains(&Some(T)), "{apply}: {others:?}");
        assert_eq!(open_cameras(&engine).len(), 2, "{apply}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The rebuild cannot open A, which is still plugged in. The camera that has its number is on air
/// as a backup, and the stream waits for A, which goes back on air under the number it has now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_the_rebuild_cannot_open_is_waited_for_not_replaced() {
    if !in_own_process(
        module_path!(),
        "a_camera_the_rebuild_cannot_open_is_waited_for_not_replaced",
    ) {
        return;
    }
    // It fails to open, or has re-enumerated and discovery must verify it again.
    for (gone, back) in [
        (a_leaves_the_bus as fn(), true),
        (renumber_a as fn(), false),
    ] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, false).await;
        let other = taker(&["video/x-h264", "video/x-h265"]);
        discovery_lists(&engine, vec![other.clone()]);
        on_close(1, gone);
        rebuild(&engine, Change::Automatic).await;
        assert_eq!(on_air(&engine).1, T);
        assert_eq!(waiting(&engine).0, [A]);
        let clock = rebind_clock(&engine);
        let opens = opened_ports().len();
        recovery_pass(&engine);
        assert_eq!(opened_ports()[opens..], [], "the other camera is not A");
        assert_eq!(on_air(&engine).1, T);
        assert_eq!(waiting(&engine).0, [A]);

        if back {
            plug("5-1", "5", "4", SERIAL, false);
        }
        discovery_lists(&engine, vec![other, a_renumbered()]);
        recovery_pass(&engine);
        assert_eq!(opened_ports()[opens..], [Some("5-1"); 2]);
        *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
        recovery_pass(&engine);
        assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()));
        assert!(waiting(&engine).0.is_empty());
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A twin of A, which reports A's serial, on its own port and number.
fn twin() -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some("UVC_Camera_video2".into()),
        ..discovered(TWIN, "6-1", &plug("6-1", "6", "9", SERIAL, false))
    }
}

/// Discovery misses A just after the engine has closed it, and then its twin looks like A under
/// a new number. It is not, while A is plugged in. Once A is unplugged, the twin takes over. If the
/// stream changes before that, the twin is a backup, and A keeps its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_replaces_a_lost_camera_only_once_it_is_unplugged() {
    if !in_own_process(
        module_path!(),
        "a_twin_replaces_a_lost_camera_only_once_it_is_unplugged",
    ) {
        return;
    }
    for change in [None, Some(Change::Apply), Some(Change::Automatic)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, true).await;
        lose_a(&engine);
        discovery_lists(&engine, vec![twin()]);
        recovery_pass(&engine);
        if let Some(change) = change {
            rebuild(&engine, change).await;
        }
        let clock = rebind_clock(&engine);
        recovery_pass(&engine);
        let opened = opened_ports().contains(&Some("6-1"));
        assert_eq!(opened, change.is_some(), "{change:?}");
        assert_eq!(active_input(&engine).as_deref(), Some(C), "{change:?}");
        assert_eq!(waiting(&engine).0, [A], "{change:?}");

        unplug_a();
        recovery_pass(&engine);
        *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
        recovery_pass(&engine);
        if change.is_none() {
            assert_eq!(on_air(&engine), (TWIN.into(), "6-1".into()));
        } else {
            assert_eq!(on_air(&engine), (C.into(), "7-1".into()), "{change:?}");
            assert_eq!(waiting(&engine).0, [A], "{change:?}");
            plug("5-1", "5", "10", SERIAL, false);
            discovery_lists(&engine, vec![a_renumbered()]);
            settle(&engine);
            assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{change:?}");
            assert_eq!(open_cameras(&engine).len(), 3, "{change:?}");
        }
        assert!(waiting(&engine).0.is_empty(), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A hangs, still plugged in, and the picture is black. A camera that is plugged in now goes on air,
/// whether it has A's serial or A's number. A keeps its place, and goes back on air once it answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_camera_covers_for_a_hung_pick() {
    if !in_own_process(module_path!(), "a_new_camera_covers_for_a_hung_pick") {
        return;
    }
    let other = || taker(&["video/x-h264", "video/x-h265"]);
    for (new, port) in [(twin as fn() -> _, "6-1"), (other, T)] {
        for passthrough in [None, Some("on")] {
            let case = format!("{port}, {passthrough:?}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, passthrough, false).await;
            discovery_lists(&engine, vec![]);
            a_leaves_the_bus();
            if passthrough.is_some() {
                super::lost_together::passthrough_fails(&engine).await;
            } else {
                stops_sending(&engine, A);
            }
            settle(&engine);
            let active = active_input(&engine);
            assert_eq!(active.as_deref(), Some(STANDBY_LEG_ID), "{case}");

            discovery_lists(&engine, vec![new()]);
            settle(&engine);
            assert_eq!(on_air(&engine).1, port, "{case}");
            assert_eq!(waiting(&engine).0, [A], "{case}");

            plug("5-1", "5", "10", SERIAL, false);
            discovery_lists(&engine, vec![a_renumbered()]);
            settle(&engine);
            assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{case}");
            assert_eq!(open_cameras(&engine).len(), 2, "{case}");
            assert!(waiting(&engine).0.is_empty(), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A and C hang, and a twin of C gets A's number. It covers for both and replaces neither of them,
/// also once A is unplugged. A goes back on air when it returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_covers_for_two_hung_cameras_and_replaces_neither() {
    if !in_own_process(
        module_path!(),
        "a_twin_covers_for_two_hung_cameras_and_replaces_neither",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    lose_a(&engine);
    stops_sending(&engine, C);
    let twin = DiscoveredDevice {
        serial: Some("UVC_Camera_video3".into()),
        ..discovered(A, T, &plug(T, "8", "6", "Z9Y8X7W6V5", false))
    };
    discovery_lists(&engine, vec![twin]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, T);
    assert_eq!(waiting(&engine).0.len(), 2);
    unplug_a();
    settle(&engine);
    assert_eq!(on_air(&engine).1, T);
    assert_eq!(waiting(&engine).0.len(), 2);
    plug("5-1", "5", "10", SERIAL, false);
    discovery_lists(&engine, vec![a_renumbered()]);
    settle(&engine);
    assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()));
    assert_eq!(waiting(&engine).0.len(), 1);
    engine.stop(None).await.expect("the stream stops");
}

/// The model and serial of A at `port`, listed under `id`.
pub(super) fn same_serial(id: &str, port: &str) -> DiscoveredDevice {
    let interface = root().join(format!("sys/devices/usb{}/{port}/{port}:1.0", &port[..1]));
    DiscoveredDevice {
        serial: Some("UVC_Camera_video2".into()),
        ..discovered(id, port, &interface)
    }
}

/// The pick drops out for a moment and is listed under another number: that of its twin, which
/// is unplugged, or which the engine has open, or one nobody had. It goes back on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_whatever_number_its_twin_has() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_whatever_number_its_twin_has",
    ) {
        return;
    }
    for (unplugged, back_as) in [(true, A), (true, "/dev/video6"), (false, A)] {
        let case = format!("the twin is unplugged: {unplugged}, back as {back_as}");
        let fixture = Fixture::new();
        let twin = bench(fixture.root());
        plug("7-1", "7", "3", SERIAL, false);
        let backup = discovered(A_NOW, T, &plug(T, "8", "6", "K1L2M3N4O5", false));
        let cameras = vec![twin, same_serial(C, "7-1"), backup];
        let engine = Arc::new(engine_with(&fixture, cameras));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(C.into());
        let started = engine.start(params).await;
        started.expect("the Start streams the pick");
        discovery_lists(&engine, vec![]);
        if unplugged {
            unplug_a();
            stops_sending(&engine, A);
            settle(&engine);
        }
        assert_eq!(on_air(&engine), (C.into(), "7-1".into()), "{case}");

        stops_sending(&engine, C);
        settle(&engine);
        assert_ne!(on_air(&engine).1, "7-1", "{case}: a backup");
        discovery_lists(&engine, vec![same_serial(back_as, "7-1")]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "7-1", "{case}: the pick is back");
        let twin: &[&str] = if unplugged { &[A] } else { &[] };
        assert_eq!(waiting(&engine).0, twin, "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Both twins stop sending and stay plugged in. The engine closes the backup first, so the
/// kernel gives each the number of the other one. The pick is still the camera at its port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twins_that_trade_numbers_while_plugged_in_keep_their_places() {
    if !in_own_process(
        module_path!(),
        "twins_that_trade_numbers_while_plugged_in_keep_their_places",
    ) {
        return;
    }
    for change in [None, Some(Change::Apply), Some(Change::Automatic)] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        plug("7-1", "7", "3", SERIAL, false);
        let engine = Arc::new(engine_with(&fixture, vec![a, same_serial(C, "7-1")]));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams A");
        engine.force_known_good(params);
        for id in [C, A] {
            stops_sending(&engine, id);
        }
        let traded = vec![same_serial(A, "7-1"), same_serial(C, "5-1")];
        discovery_lists(&engine, traded.clone());
        settle(&engine);
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{change:?}");
        if let Some(change) = change {
            // The change closes both, and discovery has them back as before.
            rebuild(&engine, change).await;
            settle(&engine);
            assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{change:?}");
        }
        assert!(waiting(&engine).0.is_empty(), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A stopped sending and the backup is on air. No change and no pass puts the camera that
/// has A's number in A's place while A is plugged in. A change makes it one more backup. Without
/// one it is A's replacement once A is unplugged, as any camera under a lost one's number is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_pick_is_replaced_only_once_it_is_unplugged() {
    if !in_own_process(
        module_path!(),
        "a_lost_pick_is_replaced_only_once_it_is_unplugged",
    ) {
        return;
    }
    for change in [None, Some(Change::Apply), Some(Change::Automatic)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, true).await;
        lose_a(&engine);
        discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
        recovery_pass(&engine);
        assert!(!opened_ports().contains(&Some(T)), "{change:?}");
        if let Some(change) = change {
            rebuild(&engine, change).await;
        }
        let _clock = rebind_clock(&engine);
        recovery_pass(&engine);
        let is_backup = opened_ports().contains(&Some(T));
        assert_eq!(is_backup, change.is_some(), "{change:?}");
        assert_eq!(active_input(&engine).as_deref(), Some(C), "{change:?}");
        assert_eq!(waiting(&engine).0, [A], "{change:?}");

        unplug_a();
        recovery_pass(&engine);
        let ports: Vec<_> = open_cameras(&engine).into_iter().map(|own| own.1).collect();
        assert!(ports.contains(&Some(format!("usb:{T}"))), "{change:?}");
        assert_eq!(ports.len(), 2, "{change:?}: {ports:?}");
        assert_eq!(
            waiting(&engine).0.is_empty(),
            change.is_none(),
            "{change:?}"
        );
        engine.stop(None).await.expect("the stream stops");
    }
}

/// `list-devices` shows the other camera under the lost one's number. Picking it is no
/// accident: the operator gets the camera the list names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_can_pick_the_camera_that_has_a_lost_ones_number() {
    if !in_own_process(
        module_path!(),
        "the_operator_can_pick_the_camera_that_has_a_lost_ones_number",
    ) {
        return;
    }
    // With an orientation the change also chooses the mode before it stops the stream.
    let landscape = cerastream_ipc::messages::SourceOrientation::Landscape;
    for orientation in [None, Some(landscape)] {
        let fixture = Fixture::new();
        let engine = oriented(&fixture, orientation).await;
        lose_a(&engine);
        discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
        let pick = serde_json::json!({"input_id": A});
        let change = engine.change_config(serde_json::from_value(pick).unwrap());
        let result = change.await.expect("the Apply runs");
        let case = format!("{orientation:?}: {result:?}");
        assert_eq!(on_air(&engine), (A.into(), T.into()), "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A was replugged and streams again, under a new number or on another port. A camera that
/// has its old number, or its own while A is open, is no more the operator's pick than any
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_keeps_the_replugged_camera_when_another_has_its_number() {
    if !in_own_process(
        module_path!(),
        "a_rebuild_keeps_the_replugged_camera_when_another_has_its_number",
    ) {
        return;
    }
    for (id, port) in [(A_NOW, "5-1"), (A, "6-1")] {
        for spare in [false, true] {
            for change in [Change::Apply, Change::Automatic] {
                let case = format!("{id} on {port}, with a backup: {spare}, {change:?}");
                let fixture = Fixture::new();
                let engine = streaming(&fixture, None, spare).await;
                let clock = rebind_clock(&engine);
                unplug_a();
                stops_sending(&engine, A);
                let interface = plug(port, &port[..1], "9", SERIAL, false);
                let back = DiscoveredDevice {
                    serial: Some("UVC_Camera_video2".into()),
                    ..discovered(id, port, &interface)
                };
                discovery_lists(&engine, vec![back]);
                recovery_pass(&engine);
                *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
                recovery_pass(&engine);
                let live = (id.to_string(), port.to_string());
                assert_eq!(on_air(&engine), live, "{case}");

                discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
                rebuild(&engine, change).await;
                assert_eq!(on_air(&engine), live, "{case}");
                engine.stop(None).await.expect("the stream stops");
            }
        }
    }
}

/// The change has closed A, and discovery lists it under a new number, as its own is taken.
/// Both cameras are plugged in, and `list-devices` names both, as before the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_lists_the_camera_that_got_a_new_number() {
    if !in_own_process(
        module_path!(),
        "a_change_lists_the_camera_that_got_a_new_number",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, false).await;
        let other = taker(&["video/x-h264"]);
        discovery_lists(&engine, vec![other.clone()]);
        let names = |engine: &Engine| -> Vec<_> {
            let rows = engine.list_devices_result().devices.into_iter();
            rows.map(|row| (row.input_id, row.physical_group_id.unwrap()))
                .collect()
        };
        let before = names(&engine);
        assert_eq!(before.len(), 2, "{change:?}");
        assert!(before.contains(&(A.into(), "usb:5-1".into())), "{change:?}");
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        on_close(opened_ports().len() - 1, {
            let (engine, seen) = (Arc::clone(&engine), Arc::clone(&seen));
            move || {
                discovery_lists(&engine, vec![other, a_renumbered()]);
                *seen.lock() = names(&engine);
            }
        });
        rebuild(&engine, change).await;
        assert_eq!(*seen.lock(), before, "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The passthrough camera is replugged and gets a new number, and another camera gets the old
/// one, under which passthrough resumes its own camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_its_camera_when_another_has_its_old_number() {
    if !in_own_process(
        module_path!(),
        "passthrough_resumes_its_camera_when_another_has_its_old_number",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, Some("on"), false).await;
    unplug_a();
    let source = {
        let inner = engine.inner.lock();
        let elements = inner.session.as_ref().unwrap().pipeline.children();
        let mut sources = elements.into_iter();
        sources.find(|element| element.name().starts_with("passthrough:"))
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.expect("the camera").upcast_ref()), "unplugged");
    run_queued(&engine).await;
    assert_eq!(waiting(&engine).0, [A]);

    plug("5-1", "5", "9", SERIAL, false);
    discovery_lists(&engine, vec![a_renumbered()]);
    recovery_pass(&engine);
    assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()));
    engine.passthrough_suspend_tick();
    discovery_lists(&engine, vec![taker(&["video/x-h264", "video/x-h265"])]);
    let dwell = Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.passthrough_suspend_tick_at(Instant::now() + dwell);
    run_queued(&engine).await;
    assert_eq!(open_cameras(&engine), [(A.into(), Some("usb:5-1".into()))]);
    let resumed = engine.inner.lock().session.as_ref().unwrap().mode;
    assert_eq!(resumed, crate::engine::SessionMode::Passthrough);
    engine.stop(None).await.expect("the stream stops");
}

/// Matching the stream's shape to the camera measures and reopens the camera on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_the_picture_keeps_the_live_camera() {
    if !in_own_process(module_path!(), "matching_the_picture_keeps_the_live_camera") {
        return;
    }
    let landscape = cerastream_ipc::messages::SourceOrientation::Landscape;
    let formats: [&[&str]; 2] = [&["video/x-h264", "video/x-h265"], &["image/jpeg"]];
    for orientation in [None, Some(landscape)] {
        for formats in formats {
            let fixture = Fixture::new();
            let engine = oriented(&fixture, orientation).await;
            discovery_lists(&engine, vec![taker(formats)]);
            let apply = serde_json::json!({"picture_shape": "match-feed"});
            let change = engine.change_config(serde_json::from_value(apply).unwrap());
            let result = change.await;
            let case = format!("{orientation:?}, {formats:?}: {result:?}");
            let applied = cerastream_ipc::messages::ConfigChangePhase::Applied;
            assert_eq!(result.expect(&case).phase, applied, "{case}");
            assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
            let is_backup = formats.contains(&"video/x-h264");
            assert_eq!(opened_ports().contains(&Some(T)), is_backup, "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// Switching the camera to MJPEG waits until the kernel has the node back, which it can only
/// tell for the right camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_switch_waits_for_the_live_camera() {
    if !in_own_process(module_path!(), "a_format_switch_waits_for_the_live_camera") {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, false).await;
    let other = DiscoveredDevice {
        hardware_serial: Some("K1L2M3N4O5".into()),
        ..taker(&["video/x-h264", "image/jpeg"])
    };
    discovery_lists(&engine, vec![other]);
    let mut to_mjpeg = engine.inner.lock().current_params.clone().unwrap();
    to_mjpeg.pipeline = "usb_mjpeg".into();
    to_mjpeg.input_mode = serde_json::from_value(serde_json::json!("mjpeg")).unwrap();
    let awaited = engine.pending_mode_barrier(&to_mjpeg);
    assert_eq!(awaited.expect("A releases its node").serial, None);
    engine.stop(None).await.expect("the stream stops");
}

/// What became of the pick's twin before the pick is lost.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Twin {
    Unplugged,
    Hangs,
    Live,
    /// Both had come back on each other's numbers before.
    LiveUnderAnother,
    /// Also plugged in at another port, and both have their own numbers again.
    Moved,
}

/// The pick, its twin on the lower number, and another model as backup.
async fn with_a_twin(fixture: &Fixture, pick: &str) -> Arc<Engine> {
    let twin = bench(fixture.root());
    plug("7-1", "7", "3", SERIAL, false);
    let backup = discovered(A_NOW, T, &plug(T, "8", "6", "K1L2M3N4O5", false));
    let cameras = vec![twin, same_serial(C, "7-1"), backup];
    let engine = Arc::new(engine_with(fixture, cameras));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(pick.into());
    let started = engine.start(params).await;
    started.expect("the Start streams the pick");
    discovery_lists(&engine, vec![]);
    engine
}

/// The pick is unplugged, and a camera with its serial is plugged in at a port that neither it
/// nor its twin had. The pick is what the operator wants on air, so that is what it replaces,
/// whatever number it gets. A twin that is still plugged in keeps its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_from_another_port() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_from_another_port",
    ) {
        return;
    }
    for (twin, back_as, backup_as) in [
        (Twin::Unplugged, A, None),
        (Twin::Unplugged, "/dev/video6", None),
        (Twin::Unplugged, A, Some(C)),
        (Twin::Hangs, A, None),
        (Twin::Live, A, None),
        (Twin::LiveUnderAnother, A, None),
        (Twin::Moved, C, None),
    ] {
        let case = format!("{twin:?}, back as {back_as}, the backup as {backup_as:?}");
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, C).await;
        match twin {
            Twin::Unplugged | Twin::Moved => unplug_a(),
            Twin::Hangs => a_leaves_the_bus(),
            Twin::Live => {}
            Twin::LiveUnderAnother => {
                stops_sending(&engine, A);
                stops_sending(&engine, C);
                let traded = vec![same_serial(C, "5-1"), same_serial(A, "7-1")];
                discovery_lists(&engine, traded);
                settle(&engine);
                discovery_lists(&engine, vec![]);
                assert_eq!(on_air(&engine), (C.into(), "7-1".into()), "{case}");
            }
        }
        let twin_is_lost = !matches!(twin, Twin::Live | Twin::LiveUnderAnother);
        if twin_is_lost {
            stops_sending(&engine, A);
            settle(&engine);
        }
        unplug_c();
        stops_sending(&engine, C);
        settle(&engine);
        if twin_is_lost {
            assert_eq!(on_air(&engine).1, T, "{case}: the backup");
        }

        plug("6-1", "6", "9", SERIAL, false);
        let mut rows = vec![same_serial(back_as, "6-1")];
        if twin == Twin::Moved {
            plug("9-1", "9", "2", SERIAL, false);
            rows.insert(0, same_serial(A, "9-1"));
        }
        if let Some(number) = backup_as {
            stops_sending(&engine, A_NOW);
            let interface = root().join("sys/devices/usb8/8-1/8-1:1.0");
            rows.push(DiscoveredDevice {
                serial: Some("UVC_Camera_video4".into()),
                ..discovered(number, T, &interface)
            });
        }
        discovery_lists(&engine, rows);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "6-1", "{case}: the pick is back");
        let twin_waits = twin_is_lost && twin != Twin::Moved;
        assert_eq!(waiting(&engine).0.len(), usize::from(twin_waits), "{case}");
        let mut ports: Vec<_> = open_cameras(&engine).into_iter().map(|c| c.1).collect();
        ports.sort();
        let mut open = vec!["usb:6-1", "usb:8-1"];
        match twin {
            Twin::Live | Twin::LiveUnderAnother => open.insert(0, "usb:5-1"),
            Twin::Moved => open.push("usb:9-1"),
            Twin::Unplugged | Twin::Hangs => {}
        }
        let open: Vec<_> = open.iter().map(|port| Some(port.to_string())).collect();
        assert_eq!(ports, open, "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The pick hangs but is plugged in, and its unplugged twin is back at another port, with the
/// number of the pick or a new one. It gets its own place back, not that of the pick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_from_another_port_does_not_replace_a_hung_pick() {
    if !in_own_process(
        module_path!(),
        "a_twin_from_another_port_does_not_replace_a_hung_pick",
    ) {
        return;
    }
    for back_as in [C, "/dev/video6"] {
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, C).await;
        unplug_a();
        stops_sending(&engine, A);
        a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        stops_sending(&engine, C);
        settle(&engine);
        plug("6-1", "6", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(back_as, "6-1")]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, T, "{back_as}: the backup stays on air");
        assert_eq!(waiting(&engine).0, [C], "{back_as}: the pick is waited for");
        assert_eq!(open_cameras(&engine).len(), 2, "{back_as}: the twin too");

        plug("7-1", "7", "3", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(C, "7-1")]);
        settle(&engine);
        assert_eq!(on_air(&engine), (C.into(), "7-1".into()), "{back_as}");
        assert!(waiting(&engine).0.is_empty(), "{back_as}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The pick is back at another port with its twin's number, and has lost its own to the backup,
/// or to a camera that is not in the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_when_another_camera_has_its_number() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_when_another_camera_has_its_number",
    ) {
        return;
    }
    for by_the_backup in [true, false] {
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, A).await;
        unplug_a();
        unplug_c();
        for id in [C, A] {
            stops_sending(&engine, id);
        }
        let (port, serial) = if by_the_backup {
            stops_sending(&engine, A_NOW);
            (T, "UVC_Camera_video4")
        } else {
            plug("9-1", "9", "2", "N3W0N3W0N3", false);
            ("9-1", "UVC_Camera_new")
        };
        settle(&engine);
        plug("6-1", "6", "9", SERIAL, false);
        let other = DiscoveredDevice {
            serial: Some(serial.into()),
            ..same_serial(A, port)
        };
        discovery_lists(&engine, vec![other, same_serial(C, "6-1")]);
        settle(&engine);
        let case = format!("by the backup: {by_the_backup}");
        assert_eq!(on_air(&engine).1, "6-1", "{case}: the pick is back");
        let mut ports: Vec<_> = open_cameras(&engine).into_iter().map(|c| c.1).collect();
        ports.sort();
        let open = ["usb:6-1", "usb:8-1"].map(|port| Some(port.to_string()));
        assert_eq!(ports, open, "{case}");
        assert_eq!(waiting(&engine).0.len(), 1, "{case}: the twin");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The pick is listed again before the engine has noticed that it, or its unplugged twin, was
/// gone. It goes back on air all the same, once the engine has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_before_its_loss_was_noticed() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_before_its_loss_was_noticed",
    ) {
        return;
    }
    // On its own port under the twin's number, with either loss noticed first.
    for lost in [[A, C], [C, A]] {
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, C).await;
        unplug_a();
        renumber_c();
        discovery_lists(&engine, vec![same_serial(A, "7-1")]);
        settle(&engine);
        for id in lost {
            stops_sending(&engine, id);
            settle(&engine);
        }
        assert_eq!(on_air(&engine).1, "7-1", "{lost:?}: the pick is back");
        assert_eq!(waiting(&engine).0, [A], "{lost:?}");
        engine.stop(None).await.expect("the stream stops");
    }
    // On another port, while the engine waits for the twin.
    let fixture = Fixture::new();
    let engine = with_a_twin(&fixture, A).await;
    unplug_c();
    stops_sending(&engine, C);
    settle(&engine);
    unplug_a();
    plug("6-1", "6", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(C, "6-1")]);
    settle(&engine);
    stops_sending(&engine, A);
    settle(&engine);
    assert_eq!(on_air(&engine), (A.into(), "6-1".into()));
    assert_eq!(waiting(&engine).0, [C]);
    engine.stop(None).await.expect("the stream stops");
}

/// The twin of the pick is unplugged. The pick is unplugged too, and is back at another port
/// just as the stream changes. It goes back on air all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_from_another_port_during_a_change() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_from_another_port_during_a_change",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        for back_as in ["/dev/video6", A, C] {
            let case = format!("{change:?}, back as {back_as}");
            let fixture = Fixture::new();
            let engine = with_a_twin(&fixture, C).await;
            let running = engine.inner.lock().current_params.clone().unwrap();
            engine.force_known_good(running);
            unplug_a();
            stops_sending(&engine, A);
            settle(&engine);
            unplug_c();
            stops_sending(&engine, C);
            settle(&engine);
            assert_eq!(on_air(&engine).1, T, "{case}: the backup");

            plug("6-1", "6", "9", SERIAL, false);
            discovery_lists(&engine, vec![same_serial(back_as, "6-1")]);
            rebuild(&engine, change).await;
            settle(&engine);
            assert_eq!(on_air(&engine).1, "6-1", "{case}: the pick is back");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The pick is unplugged and its twin drops out too. The twin is back on its own port just as the
/// stream changes, under any number. It gets its own place, and that of the pick stays free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_that_returns_during_a_change_keeps_its_own_place() {
    if !in_own_process(
        module_path!(),
        "a_twin_that_returns_during_a_change_keeps_its_own_place",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        for back_as in ["/dev/video5", C, A] {
            let case = format!("{change:?}, back as {back_as}");
            let fixture = Fixture::new();
            let engine = with_a_twin(&fixture, A).await;
            let running = engine.inner.lock().current_params.clone().unwrap();
            engine.force_known_good(running);
            unplug_a();
            unplug_c();
            for id in [A, C] {
                stops_sending(&engine, id);
            }
            settle(&engine);
            assert_eq!(on_air(&engine).1, T, "{case}: the backup");

            plug("7-1", "7", "8", SERIAL, false);
            discovery_lists(&engine, vec![same_serial(back_as, "7-1")]);
            rebuild(&engine, change).await;
            settle(&engine);
            assert_eq!(open_cameras(&engine).len(), 2, "{case}: the twin is open");
            assert_eq!(
                waiting(&engine).0.len(),
                1,
                "{case}: the pick is waited for"
            );

            plug("5-1", "5", "9", SERIAL, false);
            let number = if back_as == A { C } else { A };
            discovery_lists(&engine, vec![same_serial(number, "5-1")]);
            settle(&engine);
            assert_eq!(on_air(&engine).1, "5-1", "{case}: the pick is back");
            assert!(waiting(&engine).0.is_empty(), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// One of two twins hung. It is back at another port, and discovery lists it while the other one is
/// still there. That one is unplugged before the first one is open again, and is back later. Each of them
/// is itself: the picked one is on air, and the other one does not take its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_listed_at_another_port_is_itself_when_the_other_one_leaves() {
    if !in_own_process(
        module_path!(),
        "a_twin_listed_at_another_port_is_itself_when_the_other_one_leaves",
    ) {
        return;
    }
    let sees = [None, Some(Change::Apply), Some(Change::Automatic)];
    for (pick, change) in sees.into_iter().flat_map(|own| [(A, own), (C, own)]) {
        let case = format!("pick {pick}, {change:?}");
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, pick).await;
        let running = engine.inner.lock().current_params.clone().unwrap();
        engine.force_known_good(running);
        // The engine tries it again later each time, so it is not open at once when it is back.
        a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        stops_sending(&engine, C);
        discovery_lists(&engine, vec![same_serial(C, "7-1")]);
        settle(&engine);
        unplug_c();
        plug("9-1", "9", "8", SERIAL, false);
        let moved = || same_serial("/dev/video5", "9-1");
        discovery_lists(&engine, vec![moved()]);
        match change {
            None => recovery_pass(&engine),
            Some(change) => rebuild(&engine, change).await,
        }
        unplug_a();
        stops_sending(&engine, A);
        discovery_lists(&engine, vec![moved()]);
        settle(&engine);
        // The port the first one had tells nothing any more.
        plug("7-1", "7", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video6", "7-1")]);
        settle(&engine);
        let picked = if pick == A { "7-1" } else { "9-1" };
        assert_eq!(on_air(&engine).1, picked, "{case}");
        assert_eq!(open_cameras(&engine).len(), 3, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Two cameras with one serial are unplugged. The picked one is back first, at a new port, and counts
/// as itself. A setting changes, and before it is open again the other one is back at another new
/// port, under a lower number. The first one is still the picked one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_one_back_stays_the_pick_until_it_is_open() {
    if !in_own_process(
        module_path!(),
        "the_first_one_back_stays_the_pick_until_it_is_open",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let engine = with_a_twin(&fixture, A).await;
        let running = engine.inner.lock().current_params.clone().unwrap();
        engine.force_known_good(running);
        unplug_a();
        unplug_c();
        for id in [A, C] {
            stops_sending(&engine, id);
        }
        settle(&engine);
        assert_eq!(on_air(&engine).1, T, "{change:?}: the backup");
        plug("3-1", "3", "8", SERIAL, false);
        let first = same_serial("/dev/video6", "3-1");
        discovery_lists(&engine, vec![first.clone()]);
        rebuild(&engine, change).await;
        plug("9-1", "9", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video5", "9-1"), first]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "3-1", "{change:?}");
        assert_eq!(open_cameras(&engine).len(), 3, "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The pick is unplugged. Its twin drops out too and is back under another number, and a setting
/// changes before the engine has noticed, or the operator picks that number. The twin has one place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twin_back_unnoticed_has_one_place_after_a_change() {
    if !in_own_process(
        module_path!(),
        "a_twin_back_unnoticed_has_one_place_after_a_change",
    ) {
        return;
    }
    for (back_as, picked) in [(A, false), ("/dev/video5", false), ("/dev/video5", true)] {
        let case = format!("back as {back_as}, picked {picked}");
        let fixture = Fixture::new();
        let first = bench(fixture.root());
        plug("7-1", "7", "3", SERIAL, false);
        let cameras = vec![first, same_serial(C, "7-1"), smaller_backup()];
        let engine = Arc::new(engine_with(&fixture, cameras));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams the pick");
        engine.force_known_good(params);
        discovery_lists(&engine, vec![]);
        unplug_a();
        stops_sending(&engine, A);
        settle(&engine);

        unplug_c();
        plug("7-1", "7", "9", SERIAL, false);
        let returns = || discovery_lists(&engine, vec![same_serial(back_as, "7-1")]);
        returns();
        if picked {
            let pick = serde_json::json!({ "input_id": back_as });
            let pick = engine.change_config(serde_json::from_value(pick).unwrap());
            pick.await.expect("the pick runs");
        } else {
            rebuild(&engine, Change::Apply).await;
        }
        returns();
        settle(&engine);
        assert_eq!(open_cameras(&engine).len(), 2, "{case}");
        let waits = waiting(&engine).0;
        assert_eq!(waits.len(), 1, "{case}: waits for {waits:?}");

        plug("5-1", "5", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video7", "5-1")]);
        settle(&engine);
        let on_air = on_air(&engine).1;
        assert_eq!(on_air, if picked { "7-1" } else { "5-1" }, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The pick should be passed through and is lost. The stream adapts to a smaller backup, or an
/// Apply asks for the size of that. The backup is encoded, so the pick still has its place and goes
/// back on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_is_not_passed_through_in_place_of_the_pick() {
    if !in_own_process(
        module_path!(),
        "a_backup_is_not_passed_through_in_place_of_the_pick",
    ) {
        return;
    }
    for (adapts, unconfirmed) in [(true, false), (false, false), (false, true)] {
        goes_back_from_a_smaller_backup(adapts, unconfirmed).await;
    }
}

/// `unconfirmed` is a stream whose picture no change could confirm.
async fn goes_back_from_a_smaller_backup(adapts: bool, unconfirmed: bool) {
    use super::lost_together::{assert_route, check_apply};
    use crate::engine::SessionMode::{Passthrough, Transcode};
    use cerastream_ipc::messages::ConfigChangePhase::Applied;
    use serde_json::json;

    let fixture = Fixture::new();
    let first = bench(fixture.root());
    let engine = Arc::new(engine_with(&fixture, vec![first, smaller_backup()]));
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
    params.input_id = Some(A.into());
    params.resolution = Some("1920x1080".into());
    params.framerate = Some(30.0);
    params.failover_rate_policy = Some(cerastream_ipc::events::FailoverRatePolicy::Adapt);
    let started = engine.start(params.clone()).await;
    started.expect("the Start passes the pick through");
    engine.force_known_good(params);
    let stream = engine.inner.lock().current_stream().unwrap();
    let mode = || engine.inner.lock().session.as_ref().unwrap().mode;
    let pick = (A, "5-1");
    assert_route(&engine, Passthrough, pick);
    // A direct resize cannot start the encoder. Vertical explicitly requires it.
    check_apply(&engine, json!({"picture_shape":"vertical"}), Applied).await;
    assert_route(&engine, Transcode, pick);
    let small = json!({"picture_shape":"widescreen","resolution":"852x480"});
    check_apply(&engine, small, Applied).await;
    assert_route(&engine, Transcode, pick);
    assert_eq!(camera_size(&engine, A).await, (1920, 1080));
    recorded_camera::check_program(&engine, "852x480", 30);
    assert_eq!(open_cameras(&engine).len(), 2);
    unplug_a();
    stops_sending(&engine, A);
    settle(&engine);
    assert_eq!(on_air(&engine).1, T, "the backup");
    assert_eq!(mode(), Transcode);
    let later = Instant::now() + Duration::from_secs(600);
    if adapts {
        check_apply(&engine, json!({"resolution":"1920x1080"}), Applied).await;
        assert_eq!(on_air(&engine).1, T);
        assert_eq!(mode(), Transcode);
        recorded_camera::check_program(&engine, "1920x1080", 30);
        engine.rate_adapt_tick_at(later);
        run_queued(&engine).await;
    } else {
        engine.inner.lock().intent.unconfirmed = unconfirmed;
        check_apply(&engine, json!({"resolution":"852x480"}), Applied).await;
    }
    assert_eq!(on_air(&engine).1, T, "still the backup");
    assert_eq!(mode(), Transcode);
    recorded_camera::check_program(&engine, "852x480", 30);

    bring_back_the_pick(&engine, adapts, later).await;
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    engine.stop(None).await.expect("the stream stops");
}

async fn bring_back_the_pick(engine: &Arc<Engine>, adapts: bool, later: Instant) {
    use crate::engine::SessionMode::{Passthrough, Transcode};

    let mode = || engine.inner.lock().session.as_ref().unwrap().mode;
    let back_as = "/dev/video5";
    plug("5-1", "5", "9", SERIAL, false);
    BUS.lock().as_mut().unwrap().sizes_of_a = Some(&[(1920, 1080)]);
    discovery_lists(engine, vec![same_serial(back_as, "5-1")]);
    settle(engine);
    if adapts {
        engine.rate_adapt_tick_at(later + Duration::from_secs(600));
        let restores = engine.inner.lock().intent.pending.is_some();
        assert!(restores, "the pick is back");
        run_queued(engine).await;
    } else {
        // A can open at 1080, but cannot displace a healthy native 480 cover.
        assert_eq!(open_cameras(engine).len(), 2);
        assert_eq!(camera_size(engine, back_as).await, (1920, 1080));
        assert_eq!(on_air(engine).1, T);
        assert_eq!(mode(), Transcode);
        unplug_a();
        stops_sending(engine, back_as);
        plug("5-1", "5", "10", SERIAL, false);
        BUS.lock().as_mut().unwrap().sizes_of_a = Some(&[(1920, 1080), (852, 480)]);
        let mut returning = same_serial(back_as, "5-1");
        returning.caps_entries.push(
            CapsEntry::new("video/x-h264")
                .dims(852, 480)
                .framerate("30/1"),
        );
        returning.caps_summary = CapsSummary::from_entries(&returning.caps_entries);
        discovery_lists(engine, vec![returning]);
        settle(engine);
        assert_eq!(mode(), Transcode);
        assert_eq!(camera_size(engine, back_as).await, (852, 480));
        recorded_camera::check_program(engine, "852x480", 30);
    }
    assert_eq!(on_air(engine).1, "5-1", "the pick is on air");
    if adapts {
        assert_eq!(mode(), Passthrough);
        assert_eq!(open_cameras(engine).len(), 1, "it is passed through");
        unplug_a();
        super::lost_together::passthrough_fails(engine).await;
        settle(engine);
        assert_eq!(on_air(engine).1, T, "the pick is lost again");
        assert_eq!(mode(), Transcode);
    }
}

/// A camera of its own at T that sends 852x480.
fn smaller_backup() -> DiscoveredDevice {
    let entry = CapsEntry::new("video/x-h264")
        .dims(852, 480)
        .framerate("30/1");
    let interface = plug(T, "8", "6", "K1L2M3N4O5", false);
    discovered(A_NOW, T, &interface)
        .with_caps(CapsSummary::from_entries(std::slice::from_ref(&entry)))
        .with_caps_entries(vec![entry])
}

/// The backup sends a smaller picture, and the stream adapts to it once the pick is lost. The
/// pick is still the operator's: from another port it goes back on air, before its lost twin,
/// also if it is back just as the stream adapts or changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_goes_back_on_air_from_another_port_after_an_adaptation() {
    if !in_own_process(
        module_path!(),
        "the_pick_goes_back_on_air_from_another_port_after_an_adaptation",
    ) {
        return;
    }
    for (pick, back_as, during) in [
        (A, A, ""),
        (A, C, ""),
        (A, "/dev/video6", ""),
        (C, A, ""),
        (C, C, ""),
        (C, "/dev/video6", ""),
        (C, A, "the adaptation"),
        (C, A, "an Apply"),
        (C, A, "a rebuild"),
    ] {
        let case = format!("{pick} is picked, back as {back_as} during {during:?}");
        let twin = if pick == A { C } else { A };
        let fixture = Fixture::new();
        let first = bench(fixture.root());
        let backup = smaller_backup();
        plug("7-1", "7", "3", SERIAL, false);
        let cameras = vec![first, same_serial(C, "7-1"), backup];
        let engine = Arc::new(engine_with(&fixture, cameras));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(pick.into());
        params.resolution = Some("1920x1080".into());
        params.framerate = Some(30.0);
        params.failover_rate_policy = Some(cerastream_ipc::events::FailoverRatePolicy::Adapt);
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams the pick");
        engine.force_known_good(params);
        discovery_lists(&engine, vec![]);
        for lost in [twin, pick] {
            if lost == A {
                unplug_a();
            } else {
                unplug_c();
            }
            stops_sending(&engine, lost);
            settle(&engine);
        }
        assert_eq!(on_air(&engine).1, T, "{case}: the backup");
        let adapts = Instant::now() + Duration::from_secs(600);
        engine.rate_adapt_tick_at(adapts);
        let returns = || {
            plug("6-1", "6", "9", SERIAL, false);
            discovery_lists(&engine, vec![same_serial(back_as, "6-1")]);
        };
        if during == "the adaptation" {
            returns();
        }
        run_queued(&engine).await;
        assert_eq!(on_air(&engine).1, T, "{case}: adapted to the backup");

        if during != "the adaptation" {
            returns();
        }
        match during {
            "an Apply" => rebuild(&engine, Change::Apply).await,
            "a rebuild" => rebuild(&engine, Change::Automatic).await,
            _ => {}
        }
        settle(&engine);
        engine.rate_adapt_tick_at(adapts + Duration::from_secs(600));
        let restores = engine.inner.lock().intent.pending.is_some();
        assert!(restores, "{case}: the pick is back");
        returns();
        run_queued(&engine).await;
        assert_eq!(on_air(&engine).1, "6-1", "{case}: the pick is on air");
        engine.stop(None).await.expect("the stream stops");
    }
}
