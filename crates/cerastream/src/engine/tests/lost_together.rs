//! Both cameras of the stream are lost, and come back on each other's numbers or USB ports.
//! Both are the stream's own, so neither keeps the other one out, and each is still the camera
//! it was, also for the settings change after that.

use super::change_presence::{discovery_lists, rebuild, run_queued, Change};
use super::number_taken::{
    on_air, open_cameras, oriented, same_serial, stops_sending, streaming, A_NOW,
};
use super::rejoin_presence::beside_a;
use super::*;
use crate::engine::devices::capture_video_devices;
use crate::engine::SessionMode;
use cerastream_ipc::messages::ConfigChangePhase;

/// Where a camera is plugged in, and the number discovery lists it under, if it does yet.
type Place = (Option<&'static str>, &'static str);

/// A and C, each where it is now, if it is plugged in and answers.
pub(super) fn plugged_in(engine: &Engine, places: [Option<Place>; 2]) {
    let own = [
        (SERIAL, "UVC_Camera_video2"),
        ("Z9Y8X7W6V5", "UVC_Camera_video3"),
    ];
    let mut rows = Vec::new();
    for ((usb, serial), place) in own.into_iter().zip(places) {
        let Some((id, port)) = place else {
            continue;
        };
        a_on_the_bus(|units| units.retain(|unit| unit.port != port));
        let interface = plug(port, &port[..1], "9", usb, false);
        rows.extend(id.map(|id| DiscoveredDevice {
            serial: Some(serial.into()),
            ..discovered(id, port, &interface)
        }));
    }
    discovery_lists(engine, rows);
}

/// Long enough for every camera that is back to be opened, and for the pick to be on air.
pub(super) fn settle(engine: &Engine) {
    let clock = rebind_clock(engine);
    for _ in 0..4 {
        recovery_pass(engine);
        *clock.lock() += Duration::from_secs(5);
    }
}

/// The camera on air, by number and port, now and after a change of the stream, with `open`
/// cameras open. An open camera has no node.
async fn stays_on_air(
    engine: &Arc<Engine>,
    (id, port): (&str, &str),
    open: usize,
    change: Change,
    case: &str,
) {
    let expected = (id.to_string(), port.to_string());
    assert_eq!(
        open_cameras(engine).len(),
        open,
        "{case}: {:?}",
        waiting(engine).0
    );
    assert_eq!(on_air(engine), expected, "{case}");
    assert_eq!(waiting(engine).0.len(), 2 - open, "{case}");
    discovery_lists(engine, vec![]);
    rebuild(engine, change).await;
    settle(engine);
    assert_eq!(on_air(engine), expected, "{case}, after {change:?}");
    assert_eq!(open_cameras(engine).len(), open, "{case}, after {change:?}");
    assert_eq!(
        waiting(engine).0.len(),
        2 - open,
        "{case}, after {change:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_cameras_lost_together_come_back_as_themselves() {
    if !in_own_process(
        module_path!(),
        "two_cameras_lost_together_come_back_as_themselves",
    ) {
        return;
    }
    const NEW: &str = "/dev/video5";
    let (a_on_cs, c_on_as) = (Some((Some(C), "5-1")), Some((Some(A), "7-1")));
    let a_not_listed = Some((None, "5-1"));
    for (case, unplugged, steps, silent, back) in [
        (
            "a hub drops both, and their numbers are traded",
            true,
            vec![[a_on_cs, c_on_as]],
            None,
            (C, "5-1"),
        ),
        (
            "the same, and A's node comes later",
            true,
            vec![[a_not_listed, c_on_as], [a_on_cs, c_on_as]],
            None,
            (C, "5-1"),
        ),
        (
            "the same, and A is plugged in later",
            true,
            vec![[None, c_on_as], [a_on_cs, c_on_as]],
            None,
            (C, "5-1"),
        ),
        (
            "A has C's number, and C does not open",
            false,
            vec![[a_on_cs, Some((Some(NEW), "7-1"))]],
            Some("7-1"),
            (C, "5-1"),
        ),
        (
            "two of one model are plugged into each other's ports",
            true,
            vec![[Some((Some(A), "7-1")), Some((Some(C), "5-1"))]],
            None,
            (A, "7-1"),
        ),
    ] {
        for change in [Change::Apply, Change::Automatic] {
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, true).await;
            if unplugged {
                unplug_a();
                unplug_c();
            }
            for id in [A, C] {
                stops_sending(&engine, id);
            }
            discovery_lists(&engine, vec![]);
            settle(&engine);
            assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
            for places in &steps {
                plugged_in(&engine, *places);
                a_on_the_bus(|units| units.retain(|unit| Some(unit.port) != silent));
                settle(&engine);
            }
            let open = 2 - usize::from(silent.is_some());
            stays_on_air(&engine, back, open, change, case).await;
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The operator set an orientation for A. Both are lost, and C is back first, on A's number. A
/// comes back after a change, or without one, and nothing is waited for any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_an_orientation_is_not_waited_for_once_it_is_back() {
    if !in_own_process(
        module_path!(),
        "a_camera_with_an_orientation_is_not_waited_for_once_it_is_back",
    ) {
        return;
    }
    for change in [None, Some(Change::Apply), Some(Change::Automatic)] {
        let fixture = Fixture::new();
        let landscape = Some(cerastream_ipc::messages::SourceOrientation::Landscape);
        let engine = oriented(&fixture, landscape).await;
        unplug_a();
        unplug_c();
        for id in [A, C] {
            stops_sending(&engine, id);
        }
        discovery_lists(&engine, vec![]);
        settle(&engine);
        plugged_in(&engine, [None, Some((Some(A), "7-1"))]);
        let c = engine.device_registry_guard().get(A).unwrap().clone();
        discovery_lists(&engine, vec![h265_only(c)]);
        settle(&engine);
        if let Some(change) = change {
            stays_on_air(&engine, (A, "7-1"), 1, change, "A is away").await;
        }
        plugged_in(&engine, [Some((Some(C), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine), (C.into(), "5-1".into()), "{change:?}");
        assert_eq!(waiting(&engine), (vec![], vec![]), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A hangs, still plugged in. The backup is replugged and gets A's number, before that or
/// after it. It is on air as itself, and A is waited for. If A was still live when the
/// backup came back, the backup has kept its own ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_is_on_air_on_a_hung_picks_number() {
    if !in_own_process(
        module_path!(),
        "the_backup_is_on_air_on_a_hung_picks_number",
    ) {
        return;
    }
    for a_hangs_first in [true, false] {
        for change in [Change::Apply, Change::Automatic] {
            let case = format!("A hangs first: {a_hangs_first}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, true).await;
            let a_hangs = || {
                a_leaves_the_bus();
                stops_sending(&engine, A);
            };
            if a_hangs_first {
                a_hangs();
            }
            unplug_c();
            stops_sending(&engine, C);
            discovery_lists(&engine, vec![]);
            settle(&engine);
            plugged_in(&engine, [None, Some((Some(A), "7-1"))]);
            settle(&engine);
            if !a_hangs_first {
                assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{case}");
                a_hangs();
                settle(&engine);
            }
            let backup = if a_hangs_first { A } else { C };
            stays_on_air(&engine, (backup, "7-1"), 1, change, &case).await;

            plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
            settle(&engine);
            stays_on_air(&engine, (A_NOW, "5-1"), 2, change, &case).await;
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The backup got A's number while A is open, and keeps its node while it streams, as a camera
/// on MJPEG does. A change opens both again, each as itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_opens_the_backup_again_that_has_the_picks_number() {
    if !in_own_process(
        module_path!(),
        "a_change_opens_the_backup_again_that_has_the_picks_number",
    ) {
        return;
    }
    let both = [(A, "usb:5-1"), (C, "usb:7-1")];
    let both = both.map(|(id, port)| (id.to_string(), Some(port.to_string())));
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, true).await;
        unplug_c();
        stops_sending(&engine, C);
        discovery_lists(&engine, vec![]);
        settle(&engine);
        plugged_in(&engine, [None, Some((Some(A), "7-1"))]);
        settle(&engine);
        assert_eq!(open_cameras(&engine), both, "{change:?}: C is back");
        {
            let mut inner = engine.inner.lock();
            let legs = &mut inner.session.as_mut().unwrap().legs;
            let c = legs.iter_mut().find(|leg| leg.id == C).unwrap();
            c.held_device = None;
        }
        rebuild(&engine, change).await;
        let mut open = open_cameras(&engine);
        open.sort();
        assert_eq!(open, both, "{change:?}");
        assert_eq!(waiting(&engine), (vec![], vec![]), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The camera that is passed through stops sending, and the stream that stands in is live.
pub(super) async fn passthrough_fails(engine: &Arc<Engine>) {
    let source = {
        let inner = engine.inner.lock();
        let elements = inner.session.as_ref().unwrap().pipeline.children();
        let mut sources = elements.into_iter();
        sources.find(|element| element.name().starts_with("passthrough:"))
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner)).route(
        Some(source.expect("the camera").upcast_ref()),
        "read failed",
    );
    run_queued(engine).await;
}

/// A second camera on C's number and port. It has A's identity, as any two cameras of one model
/// have if they report no serial.
fn c_like(a: &DiscoveredDevice) -> DiscoveredDevice {
    DiscoveredDevice {
        serial: a.serial.clone(),
        ..discovered(C, "7-1", &plug("7-1", "7", "3", SERIAL, false))
    }
}

/// A is passed through and is lost. Its backup has the same identity, and is on air at once, as
/// itself. A is waited for, and never passed through in the shape of the backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_does_not_take_its_backup_for_the_lost_camera() {
    if !in_own_process(
        module_path!(),
        "passthrough_does_not_take_its_backup_for_the_lost_camera",
    ) {
        return;
    }
    // The backup is there at the Start, or is plugged in during the stream. The first stream that
    // stands in can fail, and the backup joins the black one after it.
    for (unplugged, later, retried) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (true, false, true),
    ] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let c = c_like(&a);
        let mut cameras = vec![a.clone()];
        cameras.extend((!later).then(|| c.clone()));
        let engine = Arc::new(engine_with(&fixture, cameras));
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start passes A through");
        engine.force_known_good(params);
        discovery_lists(&engine, vec![c]);
        if later {
            recovery_pass(&engine);
        }
        if unplugged {
            unplug_a();
        } else {
            a_leaves_the_bus();
        }
        if retried {
            let weak = Arc::downgrade(&engine);
            engine.set_test_session_factory(Arc::new(move || {
                *weak.upgrade().unwrap().test_session_factory.lock() = None;
                Err(EngineError::Internal("does not stand in".into()))
            }));
        }
        passthrough_fails(&engine).await;
        if retried {
            assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
            engine.passthrough_suspend_tick_at(Instant::now());
            assert!(engine.inner.lock().intent.pending.is_none());
            settle(&engine);
        }
        let backup = (C.to_string(), "7-1".to_string());
        assert_eq!(on_air(&engine), backup, "unplugged: {unplugged}");
        assert_eq!(waiting(&engine).0, [A], "unplugged: {unplugged}");
        discovery_lists(&engine, vec![]);
        settle(&engine);
        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        assert!(engine.inner.lock().intent.pending.is_none());
        assert_eq!(on_air(&engine), backup, "unplugged: {unplugged}");
        assert_eq!(waiting(&engine).0, [A], "unplugged: {unplugged}");

        plugged_in(&engine, [Some((Some(A), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{unplugged}");
        assert!(waiting(&engine).0.is_empty(), "unplugged: {unplugged}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A is unplugged, a camera with its identity is silent but listed, and a third one is on air.
/// A change still waits for both, and the silent one comes back as itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_does_not_take_a_lost_backup_for_the_other_lost_camera() {
    if !in_own_process(
        module_path!(),
        "a_change_does_not_take_a_lost_backup_for_the_other_lost_camera",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let c = c_like(&a);
        let third = discovered(A_NOW, "8-1", &plug("8-1", "8", "6", "K1L2M3N4O5", false));
        let engine = Arc::new(engine_with(&fixture, vec![a, c.clone(), h265_only(third)]));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams A");
        engine.force_known_good(params);
        unplug_a();
        a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        for id in [A, C] {
            stops_sending(&engine, id);
        }
        discovery_lists(&engine, vec![c.clone()]);
        settle(&engine);
        rebuild(&engine, change).await;
        assert_eq!(on_air(&engine).1, "8-1", "{change:?}");
        let mut lost = waiting(&engine).0;
        lost.sort();
        assert_eq!(lost, [A, C], "{change:?}");
        plug("7-1", "7", "3", SERIAL, false);
        discovery_lists(&engine, vec![c]);
        settle(&engine);
        let c = (C.to_string(), Some("usb:7-1".to_string()));
        assert!(open_cameras(&engine).contains(&c), "{change:?}");
        assert_eq!(waiting(&engine).0, [A], "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A passed through and hangs, still plugged in. The backup of the stream that stands in gets
/// A's number. It stays on air, also after a change and if it keeps its node while it is open.
/// Once A is back, A passes through again, and not the camera that has its number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_its_camera_when_the_backup_got_its_number() {
    if !in_own_process(
        module_path!(),
        "passthrough_resumes_its_camera_when_the_backup_got_its_number",
    ) {
        return;
    }
    let c_on_as = [None, Some((Some(A), "7-1"))];
    for change in [None, Some(Change::Apply), Some(Change::Automatic)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, Some("on"), true).await;
        a_leaves_the_bus();
        passthrough_fails(&engine).await;
        assert_eq!(on_air(&engine), (C.into(), "7-1".into()));

        unplug_c();
        stops_sending(&engine, C);
        discovery_lists(&engine, vec![]);
        settle(&engine);
        plugged_in(&engine, c_on_as);
        settle(&engine);
        if let Some(change) = change {
            stays_on_air(&engine, (A, "7-1"), 1, change, "A hangs").await;
        }
        plugged_in(&engine, c_on_as);
        let set_held = |held| {
            let mut inner = engine.inner.lock();
            let legs = &mut inner.session.as_mut().unwrap().legs;
            let leg = legs.iter_mut().find(|leg| leg.id == A).unwrap();
            std::mem::replace(&mut leg.held_device, held)
        };
        let held = set_held(None);
        settle(&engine);
        assert_eq!(live_cameras(&engine), [A], "{change:?}");
        set_held(held);

        plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{change:?}");
        // The change of these tests is not the one that ends a suspension.
        if change.is_none() {
            plugged_in(&engine, c_on_as);
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
            run_queued(&engine).await;
            let a = (A_NOW.to_string(), Some("usb:5-1".to_string()));
            assert_eq!(open_cameras(&engine), [a]);
            let resumed = engine.inner.lock().session.as_ref().unwrap().mode;
            assert_eq!(resumed, crate::engine::SessionMode::Passthrough);
        }
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A hangs, still plugged in, and the backup is on air. Discovery lists A again under a new
/// number, whether it answers yet or not. The operator asks for H.265, and the stream switches
/// with the backup on air, on A's old number or on its own. A goes back on air once it answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_switch_does_not_need_the_pick_that_is_waited_for() {
    use cerastream_ipc::messages::ConfigChangePhase::Applied;

    if !in_own_process(
        module_path!(),
        "a_format_switch_does_not_need_the_pick_that_is_waited_for",
    ) {
        return;
    }
    for backup in [A, C] {
        for answers in [false, true] {
            let case = format!("the backup is {backup}, A answers: {answers}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, true).await;
            a_leaves_the_bus();
            stops_sending(&engine, A);
            if backup == A {
                unplug_c();
                stops_sending(&engine, C);
                discovery_lists(&engine, vec![]);
                settle(&engine);
                plugged_in(&engine, [None, Some((Some(A), "7-1"))]);
            }
            settle(&engine);
            assert_eq!(on_air(&engine), (backup.into(), "7-1".into()), "{case}");

            let a_is_back = [Some((Some(A_NOW), "5-1")), None];
            plugged_in(&engine, a_is_back);
            if !answers {
                a_leaves_the_bus();
                settle(&engine);
            }
            let switch = serde_json::json!({"pipeline": "libuvc_h265", "input_mode": "uvc_h265"});
            let change = engine.change_config(serde_json::from_value(switch).unwrap());
            let result = change.await.expect("the Apply runs");
            assert_eq!(result.phase, Applied, "{case}: {result:?}");
            assert_eq!(on_air(&engine), (backup.into(), "7-1".into()), "{case}");
            {
                let inner = engine.inner.lock();
                let legs = &inner.session.as_ref().unwrap().legs;
                let leg = legs.iter().find(|leg| leg.id == backup).unwrap();
                let pad = leg.elements[0].static_pad("src").unwrap();
                let caps = pad.current_caps().unwrap();
                assert_eq!(caps.structure(0).unwrap().name(), "video/x-h265", "{case}");
            }

            plugged_in(&engine, a_is_back);
            settle(&engine);
            assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{case}");
            assert_eq!(waiting(&engine), (vec![], vec![]), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// Both cameras are lost, and the backup is back first. A is listed again under a new number
/// just as the stream changes. It is the camera that was waited for, so none is any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_returns_as_the_stream_changes_is_not_waited_for() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_returns_as_the_stream_changes_is_not_waited_for",
    ) {
        return;
    }
    for (backup, back_as) in [(A, C), (C, A_NOW)] {
        for change in [Change::Apply, Change::Automatic] {
            let case = format!("the backup is {backup}, {change:?}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, None, true).await;
            unplug_a();
            unplug_c();
            for id in [A, C] {
                stops_sending(&engine, id);
            }
            discovery_lists(&engine, vec![]);
            settle(&engine);
            plugged_in(&engine, [None, Some((Some(backup), "7-1"))]);
            settle(&engine);
            assert_eq!(on_air(&engine), (backup.into(), "7-1".into()), "{case}");

            plugged_in(&engine, [Some((Some(back_as), "5-1")), None]);
            rebuild(&engine, change).await;
            settle(&engine);
            assert_eq!(on_air(&engine), (back_as.into(), "5-1".into()), "{case}");
            assert_eq!(waiting(&engine), (vec![], vec![]), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The same, and the change picks A's new number: A is the pick again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_can_pick_the_new_number_of_a_camera_that_is_waited_for() {
    if !in_own_process(
        module_path!(),
        "a_change_can_pick_the_new_number_of_a_camera_that_is_waited_for",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, true).await;
    unplug_a();
    stops_sending(&engine, A);
    settle(&engine);
    assert_eq!(on_air(&engine), (C.into(), "7-1".into()));
    plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
    let pick = serde_json::json!({"input_id": A_NOW});
    let change = engine.change_config(serde_json::from_value(pick).unwrap());
    let result = change.await.expect("the Apply runs");
    let a = (A_NOW.to_string(), "5-1".to_string());
    assert_eq!(on_air(&engine), a, "{result:?}");
    assert_eq!(waiting(&engine), (vec![], vec![]), "{result:?}");
    engine.stop(None).await.expect("the stream stops");
}

/// A is passed through, drops out and is back under a new number. Before it is passed through again,
/// the operator sends a change that names A as `list-devices` does. A is not on air yet then, or it is
/// and discovery cannot list it. The change is applied. One that A cannot play is undone, and A is
/// passed through again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_can_name_a_passed_through_camera_that_has_a_new_number() {
    if !in_own_process(
        module_path!(),
        "a_change_can_name_a_passed_through_camera_that_has_a_new_number",
    ) {
        return;
    }
    let (other, twin) = (Some("Z9Y8X7W6V5"), Some(SERIAL));
    let (scaled, refused) = (Some("852x480"), Some("1280x720"));
    // Without a backup the picture is black until A is on air, and no change runs then.
    for (backup, size, port, is_on_air) in [
        (None, None, "5-1", true),
        (None, None, "6-1", true),
        (None, refused, "5-1", true),
        (other, None, "5-1", false),
        (other, scaled, "5-1", true),
        (other, refused, "5-1", false),
        (twin, None, "5-1", false),
        (twin, None, "6-1", false),
        (twin, None, "6-1", true),
        (twin, scaled, "5-1", false),
        (twin, refused, "6-1", false),
    ] {
        let case = format!("backup {backup:?}, {size:?}, back at {port}, on air: {is_on_air}");
        let fixture = Fixture::new();
        let engine = if backup == twin {
            passing_through_with_a_twin(&fixture).await
        } else {
            streaming(&fixture, Some("on"), backup.is_some()).await
        };
        let mut rows = Vec::new();
        rows.extend(backup.map(|serial| match serial {
            SERIAL => same_serial(C, "7-1"),
            _ => h265_camera(),
        }));
        unplug_a();
        discovery_lists(&engine, rows.clone());
        passthrough_fails(&engine).await;
        plug(port, &port[..1], "9", SERIAL, false);
        rows.push(same_serial(A_NOW, port));
        discovery_lists(&engine, rows);
        if is_on_air {
            on_air_again(&engine, port);
        }
        let named = format!("usb:{port}");
        let mut listed = engine.present_devices().into_iter();
        let a = listed.find(|row| row.physical_group_id.as_ref() == Some(&named));
        assert_eq!(a.unwrap().id, A_NOW, "{case}");

        let mut change = serde_json::json!({ "input_id": A_NOW });
        if let Some(size) = size {
            change["resolution"] = size.into();
        }
        let change = engine.change_config(serde_json::from_value(change).unwrap());
        let answer = change.await.expect("the change runs");
        let applied = cerastream_ipc::messages::ConfigChangePhase::Applied;
        assert_eq!(
            answer.phase == applied,
            size != refused,
            "{case}: {answer:?}"
        );
        assert_eq!(on_air(&engine), (A_NOW.into(), port.into()), "{case}");
        let waits = waiting(&engine).0;
        assert!(waits.iter().all(|id| id == C), "{case}: {waits:?}");
        assert_eq!(is_passed_through(&engine), size != scaled, "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The same, but the change names no camera. A is on air again, so discovery cannot list it. That
/// does not mean that A is gone: it stays on air, and is passed through if the change allows that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_keeps_a_passed_through_camera_that_is_on_air_again() {
    if !in_own_process(
        module_path!(),
        "a_change_keeps_a_passed_through_camera_that_is_on_air_again",
    ) {
        return;
    }
    for (size, passes) in [("1920x1080", true), ("852x480", false)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, Some("on"), false).await;
        unplug_a();
        discovery_lists(&engine, vec![]);
        passthrough_fails(&engine).await;
        plug("5-1", "5", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(A_NOW, "5-1")]);
        on_air_again(&engine, "5-1");
        let change = serde_json::json!({ "resolution": size });
        let change = engine.change_config(serde_json::from_value(change).unwrap());
        let answer = change.await.expect("the change runs");
        let applied = cerastream_ipc::messages::ConfigChangePhase::Applied;
        assert_eq!(answer.phase, applied, "{size}: {answer:?}");
        assert_eq!(on_air(&engine).1, "5-1", "{size}");
        assert_eq!(waiting(&engine), (vec![], vec![]), "{size}");
        assert_eq!(is_passed_through(&engine), passes, "{size}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A is back at `port`, and on air again in the stream that stands in. It has no node then, so
/// discovery lists only the cameras that are not open.
fn on_air_again(engine: &Engine, port: &str) {
    let listed = capture_video_devices(&engine.device_registry_guard());
    settle(engine);
    assert_eq!(on_air(engine), (A_NOW.into(), port.into()));
    let open = open_cameras(engine).into_iter().map(|(_, port)| port);
    let open: Vec<_> = open.collect();
    let rows = listed.into_iter();
    let rows = rows.filter(|row| !open.contains(&row.physical_group_id));
    discovery_lists(engine, rows.collect());
}

fn is_passed_through(engine: &Engine) -> bool {
    let inner = engine.inner.lock();
    inner.session.as_ref().unwrap().passthrough_camera.is_some()
}

/// A is lost, and the backup on air is its twin: both report one serial. The twin is no return
/// of A, so a change opens it again, also if it keeps its node, and still waits for A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_keeps_the_twin_on_air_and_waits_for_the_lost_one() {
    if !in_own_process(
        module_path!(),
        "a_change_keeps_the_twin_on_air_and_waits_for_the_lost_one",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        for keeps_its_node in [false, true] {
            let case = format!("{change:?}, the twin keeps its node: {keeps_its_node}");
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            let twin = DiscoveredDevice {
                serial: a.serial.clone(),
                ..discovered(C, "7-1", &plug("7-1", "7", "3", SERIAL, false))
            };
            let engine = Arc::new(engine_with(&fixture, vec![a, twin.clone()]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", None);
            params.input_id = Some(A.into());
            let started = engine.start(params.clone()).await;
            started.expect("the Start streams A");
            engine.force_known_good(params);
            unplug_a();
            stops_sending(&engine, A);
            discovery_lists(&engine, vec![]);
            settle(&engine);
            if keeps_its_node {
                let mut inner = engine.inner.lock();
                let legs = &mut inner.session.as_mut().unwrap().legs;
                let leg = legs.iter_mut().find(|leg| leg.id == C).unwrap();
                leg.held_device = None;
                drop(inner);
                discovery_lists(&engine, vec![twin]);
            }
            rebuild(&engine, change).await;
            settle(&engine);
            assert_eq!(live_cameras(&engine), [C], "{case}");
            assert_eq!(waiting(&engine).0, [A], "{case}");

            plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
            settle(&engine);
            assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{case}");
            assert_eq!(waiting(&engine), (vec![], vec![]), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A is passed through and hangs, with no backup. A camera with its identity is plugged in only
/// then. The next change opens that as a backup, and A is still waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_plugged_in_beside_a_hung_passthrough_camera_is_a_backup() {
    if !in_own_process(
        module_path!(),
        "a_camera_plugged_in_beside_a_hung_passthrough_camera_is_a_backup",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, Some("on"), false).await;
    let a = engine.device_registry_guard().get(A).unwrap().clone();
    discovery_lists(&engine, vec![]);
    a_leaves_the_bus();
    passthrough_fails(&engine).await;
    settle(&engine);
    let twin = c_like(&DiscoveredDevice {
        serial: Some("UVC_Camera_video2".into()),
        ..a
    });
    discovery_lists(&engine, vec![twin]);
    rebuild(&engine, Change::Automatic).await;
    settle(&engine);
    assert_eq!(on_air(&engine), (C.into(), "7-1".into()));
    assert_eq!(waiting(&engine).0, [A]);
    engine.stop(None).await.expect("the stream stops");
}

/// A is passed through, unplugged and plugged in at another port. The stream is built just then:
/// the one that stands in, or a change of it. A still goes back on air, and passes through again,
/// also beside a backup with its identity, and where that backup was plugged in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_a_camera_that_is_back_on_another_port() {
    if !in_own_process(
        module_path!(),
        "passthrough_resumes_a_camera_that_is_back_on_another_port",
    ) {
        return;
    }
    let (apply, automatic) = (Some(Change::Apply), Some(Change::Automatic));
    let other = Some("Z9Y8X7W6V5");
    // A rate adaptation has a suspension of its own.
    for (backup, port, change, resumes) in [
        (None, "6-1", None, true),
        (None, "6-1", automatic, false),
        (other, "6-1", None, true),
        (other, "6-1", apply, true),
        (other, "6-1", automatic, false),
        (Some(SERIAL), "6-1", None, true),
        (Some(SERIAL), "6-1", apply, true),
        (Some(SERIAL), "6-1", automatic, false),
        (Some(SERIAL), "7-1", None, true),
    ] {
        let case = format!("backup {backup:?}, A back at {port}, {change:?}");
        let fixture = Fixture::new();
        let engine = if backup == Some(SERIAL) {
            let a = bench(fixture.root());
            let c = c_like(&a);
            let engine = Arc::new(engine_with(&fixture, vec![a, c]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
            params.input_id = Some(A.into());
            let started = engine.start(params.clone()).await;
            started.expect("the Start passes A through");
            engine.force_known_good(params);
            engine
        } else {
            streaming(&fixture, Some("on"), backup.is_some()).await
        };
        let mut beside = Vec::new();
        beside.extend(engine.device_registry_guard().get(C).cloned());
        if port == "7-1" {
            // The backup has left its port before A is unplugged.
            unplug_c();
            beside.clear();
            discovery_lists(&engine, vec![]);
            recovery_pass(&engine);
        }
        unplug_a();
        if change.is_some() {
            discovery_lists(&engine, beside.clone());
            passthrough_fails(&engine).await;
            settle(&engine);
        }
        let back = DiscoveredDevice {
            serial: Some("UVC_Camera_video2".into()),
            ..discovered(A_NOW, port, &plug(port, &port[..1], "9", SERIAL, false))
        };
        match change {
            None => {
                beside.insert(0, back);
                discovery_lists(&engine, beside);
                passthrough_fails(&engine).await;
            }
            Some(change) => {
                discovery_lists(&engine, vec![back]);
                rebuild(&engine, change).await;
            }
        }
        settle(&engine);
        assert_eq!(on_air(&engine), (A_NOW.into(), port.into()), "{case}");
        assert!(!waiting(&engine).0.contains(&A.to_string()), "{case}");
        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        let queued = engine.inner.lock().intent.pending.is_some();
        assert_eq!(queued, resumes, "{case}: passthrough resumes");
        if resumes {
            run_queued(&engine).await;
            let resumed = engine.inner.lock().session.as_ref().unwrap().mode;
            assert_eq!(resumed, crate::engine::SessionMode::Passthrough, "{case}");
        }
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Where the lost camera is when a setting changes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LostOne {
    Away,
    /// Discovery lists it, under its old number.
    Listed,
    /// Open again, but the backup is still on air.
    Open,
}

/// A, which has 1080p and 480p, is passed through and is lost. While a backup with `sizes` is on air,
/// a change sets `size`. What is wrong if the change does not end in `phase`, or if A does not pass
/// through again once it is back: with the new size, or as before if the change is undone.
async fn wrong_after_a_change(
    sizes: &[(u32, u32)],
    lost_one: LostOne,
    size: &str,
    phase: cerastream_ipc::messages::ConfigChangePhase,
) -> Vec<String> {
    use crate::engine::SessionMode::Passthrough;
    use cerastream_ipc::messages::ConfigChangePhase::Applied;

    let with_480p = |mut camera: DiscoveredDevice| {
        let small = |media| CapsEntry::new(media).dims(852, 480).framerate("30/1");
        let small = ["video/x-h264", "video/x-h265"].map(small);
        camera.caps_entries.extend(small);
        camera
    };
    let mut wrong = Vec::new();
    // The operator can also have left the pick to the engine.
    for (rate, pick) in [(None, Some(A)), (Some(30.0), Some(A)), (None, None)] {
        let case = format!("{sizes:?}, {size}, rate {rate:?}, pick {pick:?}, A {lost_one:?}");
        let fixture = Fixture::new();
        let engine = Arc::new(beside_a(&fixture, sizes));
        let own = |id| engine.device_registry_guard().get(id).unwrap().clone();
        let (a, c) = (with_480p(own(A)), own(C));
        *engine.device_registry_guard() = registry_with_devices(vec![a, c.clone()]);
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
        params.input_id = pick.map(str::to_owned);
        params.framerate = rate;
        let started = engine.start(params.clone()).await;
        started.expect("the Start passes A through");
        engine.force_known_good(params);
        a_leaves_the_bus();
        discovery_lists(&engine, vec![c]);
        passthrough_fails(&engine).await;
        settle(&engine);
        assert_eq!(on_air(&engine).0, C, "{case}");

        let back = if lost_one == LostOne::Listed {
            A
        } else {
            A_NOW
        };
        let a_is_back = || {
            plugged_in(&engine, [Some((Some(back), "5-1")), None]);
            discovery_lists(&engine, vec![with_480p(same_serial(back, "5-1"))]);
        };
        if lost_one != LostOne::Away {
            a_is_back();
        }
        if lost_one == LostOne::Open {
            recovery_pass(&engine);
            assert_eq!(on_air(&engine).0, C, "{case}");
            assert_eq!(open_cameras(&engine).len(), 2, "{case}");
            discovery_lists(&engine, vec![]);
        }
        let apply = serde_json::json!({"resolution": size});
        let apply = engine.change_config(serde_json::from_value(apply).unwrap());
        let result = apply.await.expect("the Apply runs");
        if result.phase != phase {
            wrong.push(format!("{case}: {result:?}"));
        }
        if lost_one != LostOne::Open {
            a_is_back();
        }
        // With A there, a change can pass it through again at once.
        if engine.inner.lock().session.as_ref().unwrap().mode != Passthrough {
            settle(&engine);
            if on_air(&engine).0 != back {
                wrong.push(format!("{case}: {:?} stays on air", on_air(&engine)));
            }
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        }
        if engine.inner.lock().intent.pending.is_some() {
            run_queued(&engine).await;
        }
        let (mode, resumed, suspended) = {
            let inner = engine.inner.lock();
            let params = inner.current_params.as_ref().unwrap();
            let mode = inner.session.as_ref().unwrap().mode;
            let suspended = inner.intent.suspension.is_some();
            (mode, params.resolution.clone(), suspended)
        };
        let expected = (phase == Applied).then_some(size);
        if (mode, resumed.as_deref()) != (Passthrough, expected) {
            wrong.push(format!("{case}: ends in {mode:?} at {resumed:?}"));
        }
        if suspended {
            wrong.push(format!("{case}: still reported as suspended"));
        }
        engine.stop(None).await.expect("the stream stops");
    }
    wrong
}

/// The backup has the size that the change sets, alone or beside others, so it can play it. The
/// change is not for the backup: passthrough still comes back by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_after_a_change_to_a_size_the_backup_has() {
    use cerastream_ipc::messages::ConfigChangePhase::Applied;
    use LostOne::{Away, Listed};

    if !in_own_process(
        module_path!(),
        "passthrough_resumes_after_a_change_to_a_size_the_backup_has",
    ) {
        return;
    }
    const ONLY_IT: &[(u32, u32)] = &[(852, 480)];
    const IT_AND_1080P: &[(u32, u32)] = &[(1920, 1080), (852, 480)];
    let mut wrong = Vec::new();
    for sizes in [ONLY_IT, IT_AND_1080P] {
        for lost_one in [Away, Listed] {
            wrong.extend(wrong_after_a_change(sizes, lost_one, "852x480", Applied).await);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A is open again, but not on air yet. A change that names no camera passes it through again, and it is
/// no longer reported as lost. That the backup lacks the new size makes no difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_a_change_passes_through_again_is_not_reported_as_lost() {
    use cerastream_ipc::messages::ConfigChangePhase::Applied;

    if !in_own_process(
        module_path!(),
        "a_camera_that_a_change_passes_through_again_is_not_reported_as_lost",
    ) {
        return;
    }
    let mut wrong = Vec::new();
    for size in ["1920x1080", "852x480"] {
        wrong.extend(wrong_after_a_change(&[(640, 480)], LostOne::Open, size, Applied).await);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The backup on air can only play the resolution a change sets at a smaller size. The change is
/// applied, and passthrough comes back with it. A size that A does not have either is undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_after_a_change_the_backup_is_too_small_for() {
    use cerastream_ipc::messages::ConfigChangePhase::{Applied, Reverted};
    use LostOne::{Away, Listed};

    if !in_own_process(
        module_path!(),
        "passthrough_resumes_after_a_change_the_backup_is_too_small_for",
    ) {
        return;
    }
    const SMALL: &[(u32, u32)] = &[(852, 480)];
    const VGA: &[(u32, u32)] = &[(640, 480)];
    const LARGE_AND_SMALL: &[(u32, u32)] = &[(2560, 1440), (640, 480)];
    let cases = [
        (SMALL, Away, "1920x1080", Applied),
        (SMALL, Listed, "1920x1080", Applied),
        (VGA, Away, "1920x1080", Applied),
        (VGA, Listed, "1920x1080", Applied),
        (LARGE_AND_SMALL, Away, "1920x1080", Applied),
        (SMALL, Away, "3840x2160", Reverted),
        (SMALL, Listed, "3840x2160", Reverted),
    ];
    let mut wrong = Vec::new();
    for (sizes, lost_one, size, phase) in cases {
        wrong.extend(wrong_after_a_change(sizes, lost_one, size, phase).await);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Passthrough waits for A, and the backup on air lacks the size that is set. The operator picks that backup, alone
/// or with an automatic source. It works, so the change is applied, and the backup stays on air. Nothing waits for A
/// from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_can_name_a_smaller_backup_while_passthrough_waits() {
    if !in_own_process(
        module_path!(),
        "a_change_can_name_a_smaller_backup_while_passthrough_waits",
    ) {
        return;
    }
    for delta in [
        serde_json::json!({"input_id": C}),
        serde_json::json!({"input_id": C, "pipeline": "auto"}),
    ] {
        let fixture = Fixture::new();
        let engine = Arc::new(beside_a(&fixture, &[(852, 480)]));
        let c = engine.device_registry_guard().get(C).unwrap().clone();
        let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
        params.input_id = Some(A.into());
        params.resolution = Some("1920x1080".into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start passes A through");
        engine.force_known_good(params);
        a_leaves_the_bus();
        discovery_lists(&engine, vec![c]);
        passthrough_fails(&engine).await;
        settle(&engine);
        assert_eq!(on_air(&engine).0, C, "{delta}");
        assert!(engine.inner.lock().intent.suspension.is_some(), "{delta}");

        let change = engine.change_config(serde_json::from_value(delta.clone()).unwrap());
        let answer = change.await.expect("the change runs");
        let applied = cerastream_ipc::messages::ConfigChangePhase::Applied;
        assert_eq!(answer.phase, applied, "{delta}: {answer:?}");
        assert_eq!(on_air(&engine).0, C, "{delta}");
        assert!(engine.inner.lock().intent.suspension.is_none(), "{delta}");

        plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
        discovery_lists(&engine, vec![same_serial(A_NOW, "5-1")]);
        settle(&engine);
        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        assert!(engine.inner.lock().intent.pending.is_none(), "{delta}");
        assert_eq!(on_air(&engine).0, C, "{delta}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Both sizes of A, unless it is plugged into a slower port. The stream is set to the smaller one.
const SIZES_OF_A: &[(u32, u32)] = &[(1920, 1080), (852, 480)];

fn with_sizes(mut camera: DiscoveredDevice, sizes: &[(u32, u32)]) -> DiscoveredDevice {
    let modes = sizes.iter().flat_map(|&(w, h)| {
        let mode = move |media| CapsEntry::new(media).dims(w, h).framerate("30/1");
        ["video/x-h264", "video/x-h265"].map(mode)
    });
    camera.caps_entries = modes.collect();
    camera
}

/// A is plugged in where it has only `sizes`, and refuses every other one.
fn a_is_back_with(engine: &Engine, sizes: &'static [(u32, u32)]) {
    BUS.lock().as_mut().unwrap().sizes_of_a = Some(sizes);
    plugged_in(engine, [Some((Some(A_NOW), "5-1")), None]);
    discovery_lists(engine, vec![with_sizes(same_serial(A_NOW, "5-1"), sizes)]);
}

/// The number of A while it is open.
fn number_of_a(engine: &Engine) -> String {
    let mut open = open_cameras(engine).into_iter();
    let is_a = |own: &(String, Option<String>)| own.1.as_deref() == Some("usb:5-1");
    open.find(is_a).expect("A is open").0
}

/// The stream is set to 480p, which A and its backup C have. A is unplugged, and is back at a port where
/// it has only 1080p. It is open there like a backup, and C stays on air.
async fn a_lacks_the_set_size(fixture: &Fixture, passthrough: Option<&str>) -> Arc<Engine> {
    let engine = Arc::new(beside_a(fixture, &[(852, 480)]));
    let own = |id| engine.device_registry_guard().get(id).unwrap().clone();
    let (a, c) = (with_sizes(own(A), SIZES_OF_A), own(C));
    *engine.device_registry_guard() = registry_with_devices(vec![a, c.clone()]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    params.resolution = Some("852x480".into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    a_leaves_the_bus();
    discovery_lists(&engine, vec![c]);
    if passthrough.is_some() {
        passthrough_fails(&engine).await;
    } else {
        stops_sending(&engine, A);
    }
    settle(&engine);
    a_is_back_with(&engine, &[(1920, 1080)]);
    settle(&engine);
    assert_eq!(on_air(&engine).0, C);
    assert_eq!(open_cameras(&engine).len(), 2);
    engine
}

/// Once A is back at a port where it has the size, the stream goes back to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_back_to_a_picked_camera_that_has_the_set_size_again() {
    if !in_own_process(
        module_path!(),
        "a_stream_goes_back_to_a_picked_camera_that_has_the_set_size_again",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = a_lacks_the_set_size(&fixture, None).await;
    stops_sending(&engine, &number_of_a(&engine));
    a_is_back_with(&engine, SIZES_OF_A);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(open_cameras(&engine).len(), 2);
    engine.stop(None).await.expect("the stream stops");
}

/// Passthrough waits for A. It is not tried while A lacks the size that is set: A would refuse, and the
/// stream be interrupted for nothing. The wait goes on through a change of another setting, and through
/// one that is undone while A is alone on air. Once A has the size again, passthrough returns by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_waits_for_a_camera_that_lacks_the_set_size() {
    use crate::engine::SessionMode::{Passthrough, Transcode};
    use cerastream_ipc::messages::ConfigChangePhase::{Applied, Reverted};

    if !in_own_process(
        module_path!(),
        "passthrough_waits_for_a_camera_that_lacks_the_set_size",
    ) {
        return;
    }
    for change in ["none", "applied", "undone"] {
        let fixture = Fixture::new();
        let engine = a_lacks_the_set_size(&fixture, Some("on")).await;
        let waits = |port: &str| {
            settle(&engine);
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
            assert_eq!(on_air(&engine).1, port, "{change}");
            let inner = engine.inner.lock();
            assert!(inner.intent.pending.is_none(), "{change}");
            assert!(inner.intent.suspension.is_some(), "{change}");
            assert_eq!(inner.session.as_ref().unwrap().mode, Transcode, "{change}");
        };
        waits("7-1");
        let (delta, phase, port) = match change {
            "applied" => (serde_json::json!({"pipeline": "auto"}), Applied, "7-1"),
            _ => (
                serde_json::json!({"resolution": "3840x2160"}),
                Reverted,
                "5-1",
            ),
        };
        if change == "undone" {
            unplug_c();
            discovery_lists(&engine, vec![]);
            stops_sending(&engine, C);
            waits("5-1");
        }
        if change != "none" {
            let apply = engine.change_config(serde_json::from_value(delta).unwrap());
            let result = apply.await.expect("the change runs");
            assert_eq!(result.phase, phase, "{result:?}");
            waits(port);
        }

        stops_sending(&engine, &number_of_a(&engine));
        a_is_back_with(&engine, SIZES_OF_A);
        settle(&engine);
        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        run_queued(&engine).await;
        let mode = engine.inner.lock().session.as_ref().unwrap().mode;
        assert_eq!(mode, Passthrough, "{change}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The first camera of a layout is lost, and the second one, alone on air, is smaller than the
/// resolution a change sets. The change is applied, and the layout still comes back with the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_resumes_after_a_change_its_second_camera_is_too_small_for() {
    use crate::engine::intent::Suspension;
    use cerastream_ipc::events::SuspensionKind::CompositionPrimaryAbsent;
    use cerastream_ipc::messages::ConfigChangePhase::Applied;

    if !in_own_process(
        module_path!(),
        "a_layout_resumes_after_a_change_its_second_camera_is_too_small_for",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = Arc::new(beside_a(&fixture, &[(852, 480)]));
    let c = engine.device_registry_guard().get(C).unwrap().clone();
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    unplug_a();
    stops_sending(&engine, A);
    discovery_lists(&engine, vec![c]);
    settle(&engine);
    store_layout(&engine, A, C);
    engine.inner.lock().intent.suspension = Some(Suspension {
        kind: TransitionKind::Suspend,
        suspension_kind: CompositionPrimaryAbsent,
        since_ms: 1,
    });

    let apply = serde_json::json!({"resolution": "1920x1080"});
    let apply = engine.change_config(serde_json::from_value(apply).unwrap());
    let result = apply.await.expect("the Apply runs");
    assert_eq!(result.phase, Applied, "{result:?}");
    assert_eq!(on_air(&engine).0, C);
    plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
    settle(&engine);
    {
        let mut inner = engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
        ctx.committed_at.insert(A_NOW.into(), long_ago.unwrap());
    }
    engine.composition_suspend_tick();
    {
        let inner = engine.inner.lock();
        let request = inner.intent.pending.as_ref().expect("the layout resumes");
        assert_eq!(request.kind, TransitionKind::Resume);
        let layout = &request.projection;
        assert_eq!(layout.input_id.as_deref(), Some(A_NOW));
        assert_eq!(layout.resolution.as_deref(), Some("1920x1080"));
        assert_eq!(layout.composition.as_ref().unwrap().secondary_input_id, C);
    }
    engine.stop(None).await.expect("the stream stops");
}

/// A hub drops the camera that is passed through and its backup, which has the same identity.
/// Both come back on their own ports with a new USB address, the backup first. It is on air as
/// itself, and only A is passed through again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_its_own_camera_after_a_hub_drop() {
    if !in_own_process(
        module_path!(),
        "passthrough_resumes_its_own_camera_after_a_hub_drop",
    ) {
        return;
    }
    for before_the_stand_in in [true, false] {
        for number in [C, A] {
            let case = format!("before the stand-in: {before_the_stand_in}, back as {number}");
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            let c = c_like(&a);
            let engine = Arc::new(engine_with(&fixture, vec![a.clone(), c.clone()]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
            params.input_id = Some(A.into());
            let started = engine.start(params.clone()).await;
            started.expect("the Start passes A through");
            engine.force_known_good(params);
            discovery_lists(&engine, vec![c]);
            recovery_pass(&engine);
            unplug_a();
            unplug_c();
            let back = |id: &str, port: &'static str| DiscoveredDevice {
                serial: a.serial.clone(),
                ..discovered(id, port, &plug(port, &port[..1], "9", SERIAL, false))
            };
            discovery_lists(&engine, vec![]);
            if before_the_stand_in {
                discovery_lists(&engine, vec![back(number, "7-1")]);
            }
            passthrough_fails(&engine).await;
            if before_the_stand_in {
                assert_eq!(
                    on_air(&engine).1,
                    "7-1",
                    "{case}: there is no black picture"
                );
            } else {
                discovery_lists(&engine, vec![back(number, "7-1")]);
            }
            settle(&engine);
            assert_eq!(on_air(&engine).1, "7-1", "{case}: the backup");
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
            assert!(engine.inner.lock().intent.pending.is_none(), "{case}");

            let number = if number == A { C } else { A };
            discovery_lists(&engine, vec![back(number, "5-1")]);
            settle(&engine);
            assert_eq!(on_air(&engine).1, "5-1", "{case}: A is back");
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
            run_queued(&engine).await;
            let resumed = engine.inner.lock().session.as_ref().unwrap().mode;
            assert_eq!(resumed, crate::engine::SessionMode::Passthrough, "{case}");
            assert_eq!(opened_ports().pop(), Some(Some("5-1")), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A and its backup have one identity, and both are unplugged. The backup is plugged in at
/// another port first, and nothing tells that it is not A, so it goes on air. A is plugged in
/// where it was. Both are open then, and the stream waits for no camera that is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_back_at_its_port_is_opened_although_its_backup_has_its_place() {
    if !in_own_process(
        module_path!(),
        "a_camera_back_at_its_port_is_opened_although_its_backup_has_its_place",
    ) {
        return;
    }
    for passthrough in [None, Some("on")] {
        for number in [A, C, "/dev/video5"] {
            let case = format!("passthrough {passthrough:?}, the backup back as {number}");
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            let c = c_like(&a);
            let engine = Arc::new(engine_with(&fixture, vec![a.clone(), c.clone()]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
            params.input_id = Some(A.into());
            engine.start(params.clone()).await.expect("A streams");
            engine.force_known_good(params);
            discovery_lists(&engine, vec![c]);
            recovery_pass(&engine);
            unplug_a();
            if passthrough.is_some() {
                passthrough_fails(&engine).await;
            } else {
                stops_sending(&engine, A);
            }
            discovery_lists(&engine, vec![]);
            settle(&engine);
            unplug_c();
            stops_sending(&engine, C);
            settle(&engine);
            assert_eq!(waiting(&engine).0.len(), 2, "{case}");

            let back = |id: &str, port: &'static str| DiscoveredDevice {
                serial: a.serial.clone(),
                ..discovered(id, port, &plug(port, &port[..1], "9", SERIAL, false))
            };
            let backup = back(number, "9-1");
            discovery_lists(&engine, vec![backup.clone()]);
            settle(&engine);
            assert_eq!(on_air(&engine).1, "9-1", "{case}");
            let number = if number == A { C } else { A };
            discovery_lists(&engine, vec![backup, back(number, "5-1")]);
            settle(&engine);
            let ports = open_cameras(&engine)
                .into_iter()
                .filter_map(|(_, port)| port);
            let mut ports: Vec<_> = ports.collect();
            ports.sort();
            assert_eq!(ports, ["usb:5-1", "usb:9-1"], "{case}");
            assert!(waiting(&engine).0.is_empty(), "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The camera that was passed through is back under another number, and drops out again before
/// passthrough is back. A setting changes while it is away, or just as it returns. The stream
/// waits for one camera, not for its old number too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_through_camera_that_drops_out_twice_has_one_place() {
    if !in_own_process(
        module_path!(),
        "a_passed_through_camera_that_drops_out_twice_has_one_place",
    ) {
        return;
    }
    // The cameras refuse the smaller size, so that change is undone.
    for (size, back_as) in [
        ("1920x1080", A_NOW),
        ("1280x720", A_NOW),
        ("1920x1080", "/dev/video5"),
    ] {
        let case = format!("{size}, back as {back_as}");
        let fixture = Fixture::new();
        let engine = streaming(&fixture, Some("on"), true).await;
        discovery_lists(&engine, vec![]);
        unplug_a();
        passthrough_fails(&engine).await;
        settle(&engine);
        plugged_in(&engine, [Some((Some(A_NOW), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine), (A_NOW.into(), "5-1".into()), "{case}");
        engine.passthrough_suspend_tick_at(Instant::now());

        unplug_a();
        stops_sending(&engine, A_NOW);
        discovery_lists(&engine, vec![]);
        settle(&engine);
        assert_eq!(waiting(&engine).0, [A_NOW], "{case}");
        let returns = || plugged_in(&engine, [Some((Some(back_as), "5-1")), None]);
        if back_as != A_NOW {
            returns();
        }
        let change = serde_json::json!({ "resolution": size });
        let change = engine.change_config(serde_json::from_value(change).unwrap());
        change.await.expect("the Apply runs");
        returns();
        settle(&engine);
        assert_eq!(on_air(&engine), (back_as.into(), "5-1".into()), "{case}");
        assert!(
            waiting(&engine).0.is_empty(),
            "{case}: {:?}",
            waiting(&engine).0
        );
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Another camera has the number of the one that is passed through, and takes over once that is
/// unplugged. When the first one is back, on a number the stream uses too, all three are listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_took_over_stays_listed_once_the_first_one_is_back() {
    if !in_own_process(
        module_path!(),
        "a_camera_that_took_over_stays_listed_once_the_first_one_is_back",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let third = plug("8-1", "8", "6", "K1L2M3N4O5", false);
    let third = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered(A, "8-1", &third)
    };
    discovery_lists(&engine, vec![third, same_serial(C, "7-1")]);
    unplug_a();
    passthrough_fails(&engine).await;
    discovery_lists(&engine, vec![]);
    settle(&engine);
    assert_eq!(on_air(&engine), (A.into(), "8-1".into()));
    assert_eq!(open_cameras(&engine).len(), 2);

    plug("5-1", "5", "8", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(C, "5-1")]);
    let rows = engine.present_devices().into_iter();
    let rows = rows.map(|row| (row.physical_group_id.unwrap(), row.id));
    let listed = [("usb:5-1", "usb:5-1"), ("usb:7-1", C), ("usb:8-1", A)];
    let listed = listed.map(|(port, id)| (port.to_string(), id.to_string()));
    assert_eq!(
        rows.collect::<std::collections::BTreeMap<_, _>>(),
        listed.into()
    );
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that took over from a passed through one is the pick from then on. It is back under
/// another number, and the backup gets the old one. Passthrough resumes the pick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_resumes_the_camera_that_took_over() {
    if !in_own_process(
        module_path!(),
        "passthrough_resumes_the_camera_that_took_over",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let third = |id, devnum| {
        let third = plug("8-1", "8", devnum, "K1L2M3N4O5", false);
        let third = DiscoveredDevice {
            serial: Some("UVC_Camera_other".into()),
            ..discovered(id, "8-1", &third)
        };
        discovery_lists(&engine, vec![third]);
    };
    third(A, "6");
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    assert_eq!(on_air(&engine), (A.into(), "8-1".into()));

    unplug("8-1");
    unplug_c();
    stops_sending(&engine, A);
    stops_sending(&engine, C);
    discovery_lists(&engine, vec![]);
    settle(&engine);
    third("/dev/video5", "7");
    settle(&engine);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(A, "7-1")]);
    settle(&engine);
    assert_eq!(on_air(&engine), ("/dev/video5".into(), "8-1".into()));

    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert_eq!(open_cameras(&engine).len(), 1, "passthrough is back");
    assert_eq!(on_air(&engine).1, "8-1");
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that is passed through drops out and is back under a new number, and a setting changes
/// before the engine has noticed. The stream does not wait for its old number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_through_camera_back_unnoticed_has_one_place_after_a_change() {
    if !in_own_process(
        module_path!(),
        "a_passed_through_camera_back_unnoticed_has_one_place_after_a_change",
    ) {
        return;
    }
    // The cameras are encoded in the smallest size, and refuse the last one, so that is undone.
    // The backup can have dropped out with it, and is back later.
    let sizes = ["1920x1080", "852x480", "1280x720"];
    for (size, away) in sizes.iter().flat_map(|size| [(size, false), (size, true)]) {
        for back_as in [C, "/dev/video5"] {
            let case = format!("{size}, back as {back_as}, backup away: {away}");
            let fixture = Fixture::new();
            let engine = passing_through_with_a_twin(&fixture).await;
            unplug_a();
            plug("5-1", "5", "8", SERIAL, false);
            let backup = if back_as == C { "/dev/video4" } else { C };
            let returns = |away: bool| {
                let mut cameras = vec![same_serial(back_as, "5-1"), same_serial(backup, "7-1")];
                cameras.truncate(if away { 1 } else { 2 });
                discovery_lists(&engine, cameras);
            };
            if away {
                unplug_c();
            }
            returns(away);
            let change = serde_json::json!({ "resolution": size });
            let change = engine.change_config(serde_json::from_value(change).unwrap());
            change.await.expect("the Apply runs");
            returns(away);
            settle(&engine);
            if away {
                assert_eq!(on_air(&engine).1, "5-1", "{case}");
                plug("7-1", "7", "9", SERIAL, false);
                returns(false);
                settle(&engine);
            }
            assert_eq!(on_air(&engine).1, "5-1", "{case}");
            assert_eq!(open_cameras(&engine).len(), 2, "{case}");
            let waits = waiting(&engine).0;
            assert!(waits.is_empty(), "{case}: waits for {waits:?}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// A refused change brings passthrough back early. Then the backup is replugged and the camera is
/// lost, and the engine notices both at once. The backup has one place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_replugged_after_a_refused_change_has_one_place() {
    if !in_own_process(
        module_path!(),
        "a_backup_replugged_after_a_refused_change_has_one_place",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let both_drop_out = || {
        unplug_a();
        unplug_c();
        discovery_lists(&engine, vec![]);
    };
    rebuild(&engine, Change::Apply).await;
    both_drop_out();
    passthrough_fails(&engine).await;
    plug("5-1", "5", "8", SERIAL, false);
    plug("7-1", "7", "9", SERIAL, false);
    let cameras = vec![
        same_serial("/dev/video7", "5-1"),
        same_serial("/dev/video6", "7-1"),
    ];
    discovery_lists(&engine, cameras.clone());
    settle(&engine);
    engine.passthrough_suspend_tick_at(Instant::now());
    assert_eq!(open_cameras(&engine).len(), 2);
    refused_change(&engine).await;
    discovery_lists(&engine, cameras);
    recovery_pass(&engine);
    assert_eq!(open_cameras(&engine).len(), 1, "passthrough is back");
    assert!(engine.inner.lock().intent.suspension.is_none());

    both_drop_out();
    plug("7-1", "7", "10", SERIAL, false);
    discovery_lists(&engine, vec![same_serial("/dev/video7", "7-1")]);
    passthrough_fails(&engine).await;
    settle(&engine);
    assert_eq!(on_air(&engine).1, "7-1");
    assert_eq!(open_cameras(&engine).len(), 1);
    assert_eq!(waiting(&engine).0, [A]);
    engine.stop(None).await.expect("the stream stops");
}

/// A hub drops both cameras, and the backup is back on the number of the picked one. A setting
/// changes before the engine has noticed anything. The stream still waits for the picked one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_right_after_a_hub_drop_keeps_the_place_of_the_one_that_is_gone() {
    if !in_own_process(
        module_path!(),
        "a_change_right_after_a_hub_drop_keeps_the_place_of_the_one_that_is_gone",
    ) {
        return;
    }
    for change in [Change::Apply, Change::Automatic] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, true).await;
        discovery_lists(&engine, vec![]);
        unplug_a();
        unplug_c();
        let backup = |id| {
            plugged_in(&engine, [None, Some((Some(id), "7-1"))]);
        };
        backup(A);
        rebuild(&engine, change).await;
        backup(A);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "7-1", "{change:?}");
        assert_eq!(waiting(&engine).0.len(), 1, "{change:?}");
        plugged_in(&engine, [Some((Some("/dev/video5"), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "5-1", "{change:?}");
        assert_eq!(open_cameras(&engine).len(), 2, "{change:?}");
        assert!(waiting(&engine).0.is_empty(), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A hub drops the camera on air and its backup, and a third camera has the number of the backup.
/// The stream that is built then opens the third one, but the backup keeps its place. It is not
/// taken for the picked camera when it is back first, and that one is on air again once it is back
/// at another port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_whose_number_another_camera_has_keeps_its_place() {
    if !in_own_process(
        module_path!(),
        "a_backup_whose_number_another_camera_has_keeps_its_place",
    ) {
        return;
    }
    for (passes, change) in [(true, false), (true, true), (false, true)] {
        let case = format!("passes through: {passes}, a change: {change}");
        let fixture = Fixture::new();
        let engine = if passes {
            passing_through_with_a_twin(&fixture).await
        } else {
            encoding_with_a_twin(&fixture).await
        };
        unplug_a();
        unplug_c();
        let third = plug("8-1", "8", "6", "K1L2M3N4O5", false);
        let third = DiscoveredDevice {
            serial: Some("UVC_Camera_other".into()),
            ..discovered(C, "8-1", &third)
        };
        discovery_lists(&engine, vec![third]);
        if change {
            rebuild(&engine, Change::Apply).await;
        } else {
            passthrough_fails(&engine).await;
        }
        settle(&engine);
        assert_eq!(on_air(&engine).1, "8-1", "{case}");
        assert_eq!(waiting(&engine).0.len(), 2, "{case}");
        plug("7-1", "7", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video7", "7-1")]);
        settle(&engine);
        assert_eq!(waiting(&engine).0.len(), 1, "{case}");
        plug("3-1", "3", "8", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video5", "3-1")]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, "3-1", "{case}");
        assert_eq!(open_cameras(&engine).len(), 3, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

pub(super) fn assert_route(engine: &Engine, mode: SessionMode, (id, port): (&str, &str)) {
    assert_eq!(on_air(engine), (id.into(), port.into()));
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert_eq!(session.mode, mode);
    let direct = session
        .passthrough_camera
        .as_ref()
        .map(|camera| camera.id.as_str());
    assert_eq!(direct, (mode == SessionMode::Passthrough).then_some(id));
}

pub(super) async fn check_apply(
    engine: &Engine,
    change: serde_json::Value,
    phase: ConfigChangePhase,
) {
    let reply = engine
        .change_config(serde_json::from_value(change).unwrap())
        .await
        .expect("the change runs");
    assert_eq!(
        (reply.phase, reply.state),
        (phase, StreamState::Streaming),
        "{reply:?}"
    );
}

/// The backup is open beside the picked camera. A hub drops both, and both are back under other
/// numbers before the engine has noticed. A change then passes the picked one through. The backup
/// has one place beside it, not a second one for the unit that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_replugged_before_passthrough_is_back_has_one_place() {
    use ConfigChangePhase::{Applied, Reverted};
    use SessionMode::{Passthrough, Transcode};

    if !in_own_process(
        module_path!(),
        "a_backup_replugged_before_passthrough_is_back_has_one_place",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    discovery_lists(&engine, vec![same_serial(C, "7-1")]);
    let a = (A, "5-1");
    assert_route(&engine, Passthrough, a);
    let direct = serde_json::json!({ "resolution": "852x480" });
    check_apply(&engine, direct, Reverted).await;
    assert_route(&engine, Passthrough, a);
    // A resize cannot silently start an encoder. Vertical explicitly needs one.
    let vertical = serde_json::json!({ "picture_shape": "vertical" });
    check_apply(&engine, vertical, Applied).await;
    assert_route(&engine, Transcode, a);
    let small = serde_json::json!({ "picture_shape": "widescreen", "resolution": "852x480" });
    check_apply(&engine, small, Applied).await;
    assert_route(&engine, Transcode, a);
    assert_eq!(open_cameras(&engine).len(), 2, "both are encoded");
    discovery_lists(&engine, vec![]);
    unplug_a();
    unplug_c();
    plug("5-1", "5", "8", SERIAL, false);
    plug("7-1", "7", "9", SERIAL, false);
    let rows = [(A, "5-1"), ("/dev/video7", "7-1")];
    let rows = rows.map(|(id, port)| same_serial(id, port));
    discovery_lists(&engine, rows.to_vec());
    let native = serde_json::json!({ "resolution": "1920x1080" });
    check_apply(&engine, native, Applied).await;
    assert_route(&engine, Passthrough, a);
    assert_eq!(open_cameras(&engine).len(), 1, "A is passed through");
    let places = {
        let inner = engine.inner.lock();
        let places = inner.session.as_ref().unwrap().cameras.places();
        let ids: Vec<_> = places.map(|own| own.id().to_owned()).collect();
        ids
    };
    assert_eq!(places.len(), 2, "{places:?}");
    assert_ne!(places[0], places[1], "{places:?}");
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that was passed through is lost. It hangs, or it is unplugged. A change is undone while
/// the backup is on air. That does not mean that the camera is back: passthrough still waits for it,
/// also if the operator left the pick to the engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_still_comes_back_after_a_change_was_undone() {
    if !in_own_process(
        module_path!(),
        "passthrough_still_comes_back_after_a_change_was_undone",
    ) {
        return;
    }
    for (pick, hangs) in [
        (Some(A), true),
        (Some(A), false),
        (None, true),
        (None, false),
    ] {
        for listed in [false, true] {
            let case = format!("pick {pick:?}, hangs: {hangs}, listed: {listed}");
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            let c = c_like(&a);
            let engine = Arc::new(engine_with(&fixture, vec![a, c]));
            let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
            params.input_id = pick.map(str::to_owned);
            let started = engine.start(params.clone()).await;
            started.expect("the Start passes A through");
            engine.force_known_good(params);
            let rows = |listed: bool| {
                let a = listed.then(|| same_serial(A, "5-1"));
                a.into_iter().collect::<Vec<_>>()
            };
            discovery_lists(&engine, vec![same_serial(C, "7-1")]);
            if hangs {
                a_leaves_the_bus();
            } else {
                unplug_a();
            }
            passthrough_fails(&engine).await;
            discovery_lists(&engine, rows(listed && hangs));
            settle(&engine);
            assert_eq!(on_air(&engine).1, "7-1", "{case}");
            refused_change(&engine).await;
            assert_eq!(on_air(&engine).1, "7-1", "{case}");

            back_at_home(&engine, "/dev/video5");
            assert_eq!(on_air(&engine).1, "5-1", "{case}");
            engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
            assert!(engine.inner.lock().intent.pending.is_some(), "{case}");
            run_queued(&engine).await;
            assert_eq!(
                open_cameras(&engine).len(),
                1,
                "{case}: passthrough is back"
            );
            assert_eq!(on_air(&engine).1, "5-1", "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The picked camera has two backups with its serial, and both are unplugged. One is back at a new
/// port, and nothing tells which one it is. The other one is back at the port of either of them after
/// the picked camera was unplugged too. No picked camera was ever there, so it is the backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_at_the_port_of_one_of_two_backups_is_a_backup() {
    if !in_own_process(
        module_path!(),
        "a_camera_at_the_port_of_one_of_two_backups_is_a_backup",
    ) {
        return;
    }
    for port in ["6-1", "7-1"] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let c = c_like(&a);
        plug("6-1", "6", "4", SERIAL, false);
        let e = same_serial("/dev/video6", "6-1");
        let engine = Arc::new(engine_with(&fixture, vec![a, c, e]));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params).await;
        started.expect("the Start streams A");
        discovery_lists(&engine, vec![]);
        unplug_c();
        unplug("6-1");
        stops_sending(&engine, C);
        stops_sending(&engine, "/dev/video6");
        settle(&engine);
        plug("9-1", "9", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video5", "9-1")]);
        settle(&engine);
        assert_eq!(waiting(&engine).0.len(), 1, "{port}");

        unplug_a();
        stops_sending(&engine, A);
        plug(port, &port[..1], "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(C, port)]);
        settle(&engine);
        assert_eq!(open_cameras(&engine).len(), 2, "{port}");
        back_at_home(&engine, "/dev/video8");
        assert_eq!(on_air(&engine).1, "5-1", "{port}");
        assert_eq!(open_cameras(&engine).len(), 3, "{port}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A hub drops the passed through camera and its backup, and the first one is back at its port before
/// the engine has noticed. That is not the same as the backup being unplugged beside it. So the
/// backup is itself when it is back alone later, and the picked camera is on air once it is back too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_dropped_with_a_camera_that_was_back_at_once_is_a_backup() {
    if !in_own_process(
        module_path!(),
        "a_backup_dropped_with_a_camera_that_was_back_at_once_is_a_backup",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_a();
    unplug_c();
    plug("5-1", "5", "8", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(A_NOW, "5-1")]);
    passthrough_fails(&engine).await;
    discovery_lists(&engine, vec![same_serial(A_NOW, "5-1")]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(waiting(&engine).0, [C]);

    unplug_a();
    stops_sending(&engine, A_NOW);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial("/dev/video6", "7-1")]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "7-1");
    back_at_home(&engine, A);
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(open_cameras(&engine).len(), 2);
    assert!(waiting(&engine).0.is_empty());
    engine.stop(None).await.expect("the stream stops");
}

/// While the passed through camera is away, the operator picks a third one of another model, and that
/// one is passed through. The backup is unplugged meanwhile. It is still a camera of the stream: it
/// does not take the place of the picked one when it is back with the number of that one, and all
/// three are open in the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_unplugged_while_another_model_is_passed_through_keeps_its_place() {
    use ConfigChangePhase::Applied;
    use SessionMode::{Passthrough, Transcode};

    if !in_own_process(
        module_path!(),
        "a_backup_unplugged_while_another_model_is_passed_through_keeps_its_place",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    discovery_lists(&engine, vec![same_serial(C, "7-1"), third(A_NOW, "6")]);
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    let pick = serde_json::json!({"input_id": A_NOW, "mode": "manual"});
    let picked = engine.switch_input(serde_json::from_value(pick).unwrap());
    picked.await.expect("the third one is picked");
    let picked = (A_NOW, "8-1");
    assert_route(&engine, Transcode, picked);
    let native = serde_json::json!({ "resolution": "852x480" });
    check_apply(&engine, native, Applied).await;
    assert_route(&engine, Passthrough, picked);
    assert_eq!(open_cameras(&engine).len(), 1, "it is passed through");
    unplug_c();
    discovery_lists(&engine, vec![]);
    recovery_pass(&engine);
    let vertical = serde_json::json!({ "picture_shape": "vertical" });
    check_apply(&engine, vertical, Applied).await;
    assert_route(&engine, Transcode, picked);
    let large = serde_json::json!({ "picture_shape": "widescreen", "resolution": "1920x1080" });
    check_apply(&engine, large, Applied).await;
    assert_route(&engine, Transcode, picked);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1");
    assert_eq!(waiting(&engine).0.len(), 2);

    unplug("8-1");
    stops_sending(&engine, A_NOW);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(A_NOW, "7-1")]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "7-1");
    assert_eq!(waiting(&engine).0.len(), 2);
    plug("5-1", "5", "9", SERIAL, false);
    let rows = vec![same_serial("/dev/video5", "5-1"), third("/dev/video8", "9")];
    discovery_lists(&engine, rows);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1");
    assert_eq!(open_cameras(&engine).len(), 3);
    engine.stop(None).await.expect("the stream stops");
}

/// A camera of another model at 8-1. It is passed through in the smallest size only.
pub(super) fn third(id: &str, devnum: &'static str) -> DiscoveredDevice {
    let interface = plug("8-1", "8", devnum, "K1L2M3N4O5", false);
    let entry = CapsEntry::new("video/x-h264")
        .dims(852, 480)
        .framerate("30/1");
    let third = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered(id, "8-1", &interface)
    };
    third
        .with_caps(CapsSummary::from_entries(std::slice::from_ref(&entry)))
        .with_caps_entries(vec![entry])
}

/// The backup is unplugged while its twin is passed through, and that one is unplugged later. Both
/// are back, the backup at its own port with the picked number, and each is itself. If the backup
/// is back alone, it counts as the picked one, but the other one is opened too once it is back. A
/// change that was undone in between makes no difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_unplugged_beside_a_passed_through_camera_is_not_forgotten() {
    if !in_own_process(
        module_path!(),
        "a_backup_unplugged_beside_a_passed_through_camera_is_not_forgotten",
    ) {
        return;
    }
    for (undone, alone) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("undone {undone}, alone {alone}");
        let fixture = Fixture::new();
        let engine = passing_through_with_a_twin(&fixture).await;
        unplug_c();
        discovery_lists(&engine, vec![]);
        engine.capture_rebind_tick();
        if undone {
            refused_change(&engine).await;
            engine.capture_rebind_tick();
        }
        unplug_a();
        passthrough_fails(&engine).await;
        plug("7-1", "7", "9", SERIAL, false);
        if alone {
            discovery_lists(&engine, vec![same_serial(A, "7-1")]);
            settle(&engine);
            assert_eq!(on_air(&engine).1, "7-1", "{case}");
        }
        plug("6-1", "6", "8", SERIAL, false);
        let both = [(A, "7-1"), ("/dev/video6", "6-1")];
        let both = both.map(|(id, port)| same_serial(id, port));
        discovery_lists(&engine, both.to_vec());
        settle(&engine);
        assert_eq!(
            on_air(&engine).1,
            if alone { "7-1" } else { "6-1" },
            "{case}"
        );
        assert_eq!(open_cameras(&engine).len(), 2, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The backup is unplugged while its twin is passed through, and that one is unplugged later. The
/// backup is back alone and hangs. It counts as the picked one, but it is not open. So the picked
/// one is still itself when it is back at its own port. At a new port nothing tells it apart, but it
/// is opened and covers for the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_is_opened_although_its_backup_hangs_and_counts_as_it() {
    if !in_own_process(
        module_path!(),
        "the_pick_is_opened_although_its_backup_hangs_and_counts_as_it",
    ) {
        return;
    }
    for (port, changed) in [("5-1", false), ("5-1", true), ("6-1", false), ("6-1", true)] {
        let case = format!("back at {port}, changed: {changed}");
        let fixture = Fixture::new();
        let engine = passing_through_with_a_twin(&fixture).await;
        unplug_c();
        discovery_lists(&engine, vec![]);
        engine.capture_rebind_tick();
        unplug_a();
        passthrough_fails(&engine).await;
        let backup = same_serial("/dev/video5", "7-1");
        plug("7-1", "7", "9", SERIAL, false);
        a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        discovery_lists(&engine, vec![backup.clone()]);
        settle(&engine);
        if changed {
            let change = serde_json::json!({ "resolution": "852x480" });
            let change = engine.change_config(serde_json::from_value(change).unwrap());
            change.await.expect_err("no camera is open");
        }
        plug(port, &port[..1], "8", SERIAL, false);
        let pick = same_serial("/dev/video6", port);
        discovery_lists(&engine, vec![pick, backup]);
        settle(&engine);
        assert_eq!(on_air(&engine).1, port, "{case}");
        assert_eq!(waiting(&engine).0.len(), 1, "{case}");

        unplug("7-1");
        plug("7-1", "7", "10", SERIAL, false);
        // Discovery makes a new row for it.
        discovery_lists(&engine, vec![same_serial("/dev/video5", "7-1")]);
        // After a hang the engine waits for up to half a minute between two tries.
        let now = rebind_clock(&engine);
        for _ in 0..12 {
            recovery_pass(&engine);
            *now.lock() += Duration::from_secs(5);
        }
        let pick = if port == "5-1" { port } else { "7-1" };
        assert_eq!(on_air(&engine).1, pick, "{case}");
        assert_eq!(open_cameras(&engine).len(), 2, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The backup of a passed through camera that hangs has the same identity, and is plugged in at
/// another port. After a change the stream does not wait for it at the port it left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_that_moved_has_one_place_after_a_change() {
    if !in_own_process(
        module_path!(),
        "a_backup_that_moved_has_one_place_after_a_change",
    ) {
        return;
    }
    let changes = [Change::Apply, Change::Automatic];
    // A change can learn of the loss first. It is undone, and that stream stands in too.
    let cases = changes.map(|change| (change, false));
    for (change, undone) in cases.into_iter().chain([(Change::Apply, true)]) {
        let (fixture, moved) = (Fixture::new(), "/dev/video5");
        let engine = passing_through_with_a_twin(&fixture).await;
        a_leaves_the_bus();
        if undone {
            rebuild(&engine, Change::Apply).await;
        } else {
            passthrough_fails(&engine).await;
        }
        settle(&engine);
        let backup = (C.into(), "7-1".into());
        assert_eq!(on_air(&engine), backup, "{change:?}, undone: {undone}");

        unplug_c();
        stops_sending(&engine, C);
        let interface = plug("9-1", "9", "8", SERIAL, false);
        let backup = DiscoveredDevice {
            serial: Some("UVC_Camera_video2".into()),
            ..discovered(moved, "9-1", &interface)
        };
        discovery_lists(&engine, vec![backup]);
        settle(&engine);
        assert_eq!(on_air(&engine), (moved.into(), "9-1".into()), "{change:?}");
        rebuild(&engine, change).await;
        settle(&engine);
        assert_eq!(on_air(&engine), (moved.into(), "9-1".into()), "{change:?}");
        assert_eq!(waiting(&engine).0, [A], "{change:?}");

        plugged_in(&engine, [Some((Some(A), "5-1")), None]);
        settle(&engine);
        assert_eq!(on_air(&engine), (A.into(), "5-1".into()), "{change:?}");
        assert!(waiting(&engine).0.is_empty(), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Passthrough cannot come back, because its camera drops out just then. The stream that stands
/// in again still has the backup with the same identity as a backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_resume_does_not_take_the_backup_for_the_lost_camera() {
    if !in_own_process(
        module_path!(),
        "a_failed_resume_does_not_take_the_backup_for_the_lost_camera",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let later = || Instant::now() + Duration::from_secs(60);
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    plugged_in(&engine, [Some((Some(A), "5-1")), None]);
    settle(&engine);
    engine.passthrough_suspend_tick_at(later());
    unplug_a();
    discovery_lists(&engine, vec![]);
    run_queued(&engine).await;
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    let interface = root().join("sys/devices/usb7/7-1/7-1:1.0");
    let backup = DiscoveredDevice {
        serial: Some("UVC_Camera_video2".into()),
        ..discovered(C, "7-1", &interface)
    };
    discovery_lists(&engine, vec![backup]);
    engine.passthrough_suspend_tick_at(later());
    run_queued(&engine).await;
    discovery_lists(&engine, vec![]);
    settle(&engine);
    assert_eq!(on_air(&engine), (C.into(), "7-1".into()));
    assert_eq!(waiting(&engine).0, [A]);
    engine.passthrough_suspend_tick_at(later());
    assert!(engine.inner.lock().intent.pending.is_none());
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that was passed through is back under another number, and its backup comes back on the
/// old one. Passthrough is that of the first one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_comes_back_to_its_camera_not_to_its_old_number() {
    if !in_own_process(
        module_path!(),
        "passthrough_comes_back_to_its_camera_not_to_its_old_number",
    ) {
        return;
    }
    // A change can learn of the loss first. It is undone, and that stream stands in too.
    for undone in [false, true] {
        let fixture = Fixture::new();
        let engine = passing_through_with_a_twin(&fixture).await;
        unplug_a();
        if undone {
            rebuild(&engine, Change::Apply).await;
        } else {
            passthrough_fails(&engine).await;
        }
        settle(&engine);
        unplug_c();
        stops_sending(&engine, C);
        plug("5-1", "5", "8", SERIAL, false);
        discovery_lists(&engine, vec![same_serial("/dev/video5", "5-1")]);
        settle(&engine);
        plug("7-1", "7", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(A, "7-1")]);
        settle(&engine);
        let own = ("/dev/video5".into(), "5-1".into());
        assert_eq!(on_air(&engine), own, "undone: {undone}");
        assert_eq!(open_cameras(&engine).len(), 2, "undone: {undone}");

        engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
        run_queued(&engine).await;
        let open = open_cameras(&engine).len();
        assert_eq!(open, 1, "undone: {undone}, passthrough is back");
        assert_eq!(on_air(&engine).1, "5-1", "undone: {undone}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A backup is plugged in while a camera with its identity is passed through, and has the number
/// of that one. They drop out together, and each keeps its own place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_on_the_number_of_the_passed_through_camera_keeps_its_place() {
    if !in_own_process(
        module_path!(),
        "a_backup_on_the_number_of_the_passed_through_camera_keeps_its_place",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_c();
    recovery_pass(&engine);
    let backup = |devnum| {
        plug("7-1", "7", devnum, SERIAL, false);
        discovery_lists(&engine, vec![same_serial(A, "7-1")]);
    };
    backup("8");
    recovery_pass(&engine);
    unplug_a();
    unplug_c();
    discovery_lists(&engine, vec![]);
    passthrough_fails(&engine).await;
    assert_eq!(waiting(&engine).0.len(), 2, "{:?}", waiting(&engine).0);
    backup("9");
    settle(&engine);
    assert_eq!(on_air(&engine).1, "7-1");
    assert_eq!(waiting(&engine).0.len(), 1, "{:?}", waiting(&engine).0);
    plug("5-1", "5", "8", SERIAL, false);
    discovery_lists(&engine, vec![same_serial("/dev/video5", "5-1")]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1");
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that is passed through is unplugged, and two changes are refused. The backup is on air,
/// but that does not make it the camera to pass through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_changes_do_not_pass_the_backup_through() {
    if !in_own_process(
        module_path!(),
        "refused_changes_do_not_pass_the_backup_through",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    for _ in 0..2 {
        refused_change(&engine).await;
        assert_eq!(on_air(&engine).1, "7-1");
        assert_eq!(waiting(&engine).0, [A]);
    }
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(open_cameras(&engine).len(), 2);
    engine.stop(None).await.expect("the stream stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twins_lost_after_the_rollback_probe_keep_the_stream_on_air() {
    if !in_own_process(
        module_path!(),
        "twins_lost_after_the_rollback_probe_keep_the_stream_on_air",
    ) {
        return;
    }
    rollback_loses_twins(true, false).await;
    rollback_loses_twins(false, false).await;
    rollback_loses_twins(true, true).await;
}

async fn rollback_loses_twins(with_spare: bool, at_open: bool) {
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let mut cameras = vec![same_serial(C, "7-1")];
    if with_spare {
        let other = plug("8-1", "8", "6", "K1L2M3N4O5", false);
        cameras.push(discovered("/dev/video6", "8-1", &other));
    }
    discovery_lists(&engine, cameras);
    // The refused size never connects. Rollback has probed A but not opened it for playback.
    let restoring = Arc::clone(&engine);
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        assert!(restoring.inner.lock().rebuild.restoring);
        let unplug = || {
            unplug_a();
            unplug_c();
        };
        if at_open {
            let mut bus = BUS.lock();
            let bus = bus.as_mut().unwrap();
            bus.on_ready = Some((bus.ready, Box::new(unplug)));
        } else {
            unplug();
        }
    }));
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let result = engine.change_config(serde_json::from_value(change).unwrap());
    let result = result.await.expect("the change runs");
    assert!(BUS.lock().as_ref().unwrap().on_connect.is_none());
    assert!(BUS.lock().as_ref().unwrap().on_ready.is_none());
    assert_eq!(
        (result.phase, result.state),
        (
            cerastream_ipc::messages::ConfigChangePhase::Reverted,
            StreamState::Streaming
        ),
        "{result:?}"
    );
    if with_spare {
        assert_eq!(on_air(&engine).1, "8-1");
    } else {
        assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    }
    assert!(!is_passed_through(&engine));
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert!(is_passed_through(&engine));
    assert_eq!(on_air(&engine).1, "5-1");
    engine.stop(None).await.expect("the stream stops");
}

/// Both twins drop out while a third camera keeps streaming. Only the backup comes
/// back, on the number originally picked, just before a settings change.
async fn backup_on_the_picked_number(fixture: &Fixture) -> Arc<Engine> {
    let engine = passing_through_with_a_twin(fixture).await;
    let third = plug("8-1", "8", "6", "K1L2M3N4O5", false);
    let mut third = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered("/dev/video6", "8-1", &third)
    };
    // It has the size that the change below asks for.
    let small = |media| CapsEntry::new(media).dims(852, 480).framerate("30/1");
    third
        .caps_entries
        .extend(["video/x-h264", "video/x-h265"].map(small));
    discovery_lists(&engine, vec![same_serial(C, "7-1"), third]);
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    back_at_home(&engine, "/dev/video7");
    unplug_a();
    unplug_c();
    stops_sending(&engine, "/dev/video7");
    stops_sending(&engine, C);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(A, "7-1")]);
    engine
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_does_not_pass_through_the_twin_on_the_picked_number() {
    if !in_own_process(
        module_path!(),
        "rollback_does_not_pass_through_the_twin_on_the_picked_number",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = backup_on_the_picked_number(&fixture).await;
    let change = serde_json::json!({ "resolution": "3840x2160" });
    let result = engine.change_config(serde_json::from_value(change).unwrap());
    let result = result.await.expect("the change is undone");
    assert_eq!(
        result.phase,
        cerastream_ipc::messages::ConfigChangePhase::Reverted
    );
    assert!(!is_passed_through(&engine), "the twin is not the pick");
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1");
    assert_eq!(open_cameras(&engine).len(), 2);
    assert_eq!(waiting(&engine).0.len(), 1);
    unplug("8-1");
    stops_sending(&engine, "/dev/video6");
    assert_eq!(on_air(&engine).1, "7-1");
    assert!(!is_passed_through(&engine));
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert!(is_passed_through(&engine));
    assert_eq!(on_air(&engine).1, "5-1");
    engine.stop(None).await.expect("the stream stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_pick_wins_when_the_twin_takes_the_old_number() {
    if !in_own_process(
        module_path!(),
        "a_new_pick_wins_when_the_twin_takes_the_old_number",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = backup_on_the_picked_number(&fixture).await;
    let pick = serde_json::json!({ "input_id": "/dev/video6" });
    let result = engine.change_config(serde_json::from_value(pick).unwrap());
    let result = result.await.expect("the pick runs");
    assert_eq!(
        result.phase,
        cerastream_ipc::messages::ConfigChangePhase::Applied
    );
    settle(&engine);
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "8-1");
    engine.stop(None).await.expect("the stream stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_on_the_picked_number_during_a_change_is_no_pick() {
    if !in_own_process(
        module_path!(),
        "a_backup_on_the_picked_number_during_a_change_is_no_pick",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = backup_on_the_picked_number(&fixture).await;
    let smaller = serde_json::json!({ "resolution": "852x480" });
    let smaller = engine.change_config(serde_json::from_value(smaller).unwrap());
    smaller.await.expect("the Apply runs");
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1", "the third one");
    assert_eq!(open_cameras(&engine).len(), 2);
    assert_eq!(waiting(&engine).0.len(), 1, "{:?}", waiting(&engine).0);
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(open_cameras(&engine).len(), 3);
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that is passed through moves to another port and has its backup's number, and that
/// one has the picked number. A setting changes before the engine has noticed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_camera_that_traded_numbers_with_its_backup_is_still_the_pick() {
    if !in_own_process(
        module_path!(),
        "a_moved_camera_that_traded_numbers_with_its_backup_is_still_the_pick",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_a();
    unplug_c();
    plug("8-1", "8", "8", SERIAL, false);
    plug("7-1", "7", "9", SERIAL, false);
    let cameras = || vec![same_serial(A, "7-1"), same_serial(C, "8-1")];
    discovery_lists(&engine, cameras());
    rebuild(&engine, Change::Apply).await;
    discovery_lists(&engine, cameras());
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1");
    assert_eq!(open_cameras(&engine).len(), 2);
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// Three cameras have one serial. The one that is passed through is unplugged, and the other two
/// drop out too and are back with numbers of the first two. Each is still itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_backups_with_new_numbers_are_still_backups() {
    if !in_own_process(
        module_path!(),
        "two_backups_with_new_numbers_are_still_backups",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let backups = |numbers: [&str; 2], devnum| {
        plug("7-1", "7", devnum, SERIAL, false);
        plug("6-1", "6", devnum, SERIAL, false);
        let [first, second] = numbers;
        let cameras = vec![same_serial(first, "7-1"), same_serial(second, "6-1")];
        discovery_lists(&engine, cameras);
    };
    unplug_c();
    backups([C, "/dev/video4"], "8");
    recovery_pass(&engine);
    unplug_a();
    unplug_c();
    unplug("6-1");
    backups([A, C], "9");
    passthrough_fails(&engine).await;
    settle(&engine);
    assert_eq!(open_cameras(&engine).len(), 2);
    assert_eq!(waiting(&engine).0.len(), 1, "{:?}", waiting(&engine).0);
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    let resumes = engine.inner.lock().intent.pending.is_some();
    assert!(!resumes, "no backup is passed through");
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    assert_eq!(open_cameras(&engine).len(), 3);
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that was passed through is back under another number, and a new camera has the one
/// that was picked. When the first one is unplugged again, the new one is not taken for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_camera_on_the_picked_number_is_no_pick() {
    if !in_own_process(
        module_path!(),
        "a_new_camera_on_the_picked_number_is_no_pick",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    let new = plug("8-1", "8", "6", "K1L2M3N4O5", false);
    let new = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered(A, "8-1", &new)
    };
    plug("5-1", "5", "8", SERIAL, false);
    let cameras = vec![new.clone(), same_serial("/dev/video5", "5-1")];
    discovery_lists(&engine, cameras);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "5-1");
    discovery_lists(&engine, vec![new]);
    recovery_pass(&engine);
    unplug_a();
    rebuild(&engine, Change::Apply).await;
    settle(&engine);
    back_at_home(&engine, "/dev/video6");
    assert_eq!(on_air(&engine).1, "5-1");
    engine.stop(None).await.expect("the stream stops");
}

/// A third camera is plugged in while A is passed through, and gets A's free number. A is replugged
/// and gets another one, and a setting changes before the engine has noticed, so passthrough ends.
/// The stream that stands in opens all three, and the third one is a backup like the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_camera_on_the_picked_number_is_a_backup_once_passthrough_ends() {
    if !in_own_process(
        module_path!(),
        "a_third_camera_on_the_picked_number_is_a_backup_once_passthrough_ends",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    let third = plug("8-1", "8", "6", "K1L2M3N4O5", false);
    let third = DiscoveredDevice {
        serial: Some("UVC_Camera_other".into()),
        ..discovered(A, "8-1", &third)
    };
    discovery_lists(&engine, vec![same_serial(C, "7-1"), third.clone()]);
    unplug_a();
    plug("5-1", "5", "8", SERIAL, false);
    let cameras = || {
        let a = same_serial("/dev/video5", "5-1");
        vec![same_serial(C, "7-1"), third.clone(), a]
    };
    discovery_lists(&engine, cameras());
    rebuild(&engine, Change::Apply).await;
    discovery_lists(&engine, cameras());
    settle(&engine);
    let ports: Vec<_> = open_cameras(&engine).into_iter().map(|own| own.1).collect();
    assert_eq!(ports.len(), 3, "{ports:?}");
    assert!(ports.contains(&Some("usb:8-1".into())), "{ports:?}");
    assert_eq!(on_air(&engine).1, "5-1");
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// The camera that is passed through is replugged at another port, and another one has the number
/// that was picked. The engine or a change notices only then. The other one is a backup, and the
/// picked camera is on air again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_camera_is_the_pick_although_a_third_one_has_its_number() {
    if !in_own_process(
        module_path!(),
        "a_moved_camera_is_the_pick_although_a_third_one_has_its_number",
    ) {
        return;
    }
    // The engine never adapts a stream that is passed through.
    for change in [None, Some(Change::Apply)] {
        let fixture = Fixture::new();
        let engine = passing_through_with_a_twin(&fixture).await;
        let third = plug("8-1", "8", "6", "K1L2M3N4O5", false);
        let third = DiscoveredDevice {
            serial: Some("UVC_Camera_other".into()),
            ..discovered(A, "8-1", &third)
        };
        unplug_a();
        plug("3-1", "3", "8", SERIAL, false);
        let cameras = || {
            let a = same_serial("/dev/video6", "3-1");
            vec![same_serial(C, "7-1"), third.clone(), a]
        };
        discovery_lists(&engine, cameras());
        match change {
            None => passthrough_fails(&engine).await,
            Some(change) => rebuild(&engine, change).await,
        }
        discovery_lists(&engine, cameras());
        settle(&engine);
        assert_eq!(on_air(&engine).1, "3-1", "{change:?}");
        assert_eq!(open_cameras(&engine).len(), 3, "{change:?}");
        assert!(waiting(&engine).0.is_empty(), "{change:?}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The camera that was passed through is away. The stream has a size it cannot pass through, then
/// the old one again, and the change after that is undone. The backup that was on air all the time
/// is still no pick, and the picked camera is passed through once it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_undone_after_passthrough_ended_does_not_pass_the_backup_through() {
    if !in_own_process(
        module_path!(),
        "a_change_undone_after_passthrough_ended_does_not_pass_the_backup_through",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = passing_through_with_a_twin(&fixture).await;
    unplug_a();
    passthrough_fails(&engine).await;
    settle(&engine);
    for size in ["852x480", "1920x1080"] {
        let change = serde_json::json!({ "resolution": size });
        let change = engine.change_config(serde_json::from_value(change).unwrap());
        change.await.expect("the change runs");
        settle(&engine);
    }
    refused_change(&engine).await;
    assert_eq!(on_air(&engine).1, "7-1");
    assert_eq!(waiting(&engine).0, [A]);
    back_at_home(&engine, "/dev/video5");
    assert_eq!(on_air(&engine).1, "5-1");
    engine.stop(None).await.expect("the stream stops");
}

/// The backup hangs until the engine waits longer between two tries, and is unplugged. A twin the
/// stream does not know has its number at another port, before the next try. The backup is back at
/// its own port then, under a new number. One of the two is open, and covers for the picked camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_the_number_of_a_backup_that_hung_is_opened() {
    if !in_own_process(
        module_path!(),
        "a_camera_with_the_number_of_a_backup_that_hung_is_opened",
    ) {
        return;
    }
    for hung in [false, true] {
        let case = format!("hung: {hung}");
        let fixture = Fixture::new();
        let engine = encoding_with_a_twin(&fixture).await;
        let now = rebind_clock(&engine);
        if hung {
            c_hangs(&engine, &now);
        }
        unplug("7-1");
        if !hung {
            stops_sending(&engine, C);
        }
        plug("6-1", "6", "9", SERIAL, false);
        let other = same_serial(C, "6-1");
        discovery_lists(&engine, vec![other.clone()]);
        recovery_pass(&engine);
        plug("7-1", "7", "10", SERIAL, false);
        for _ in 0..12 {
            *now.lock() += Duration::from_secs(5);
            let own = same_serial("/dev/video6", "7-1");
            let is_open = |row: &DiscoveredDevice| {
                let mut open = open_cameras(&engine).into_iter();
                open.any(|(_, port)| port == row.physical_group_id)
            };
            let mut rows = vec![other.clone(), own];
            rows.retain(|row| !is_open(row));
            discovery_lists(&engine, rows);
            recovery_pass(&engine);
        }
        assert_eq!(open_cameras(&engine).len(), 2, "{case}");
        assert!(waiting(&engine).0.is_empty(), "{case}");
        assert_eq!(on_air(&engine).1, "5-1", "{case}");
        unplug("5-1");
        stops_sending(&engine, A);
        assert_ne!(on_air(&engine).1, "5-1", "{case}: the backup covers for A");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The picked camera hangs, and is moved to another port with its number. The backup is moved to
/// the port the picked one had, before the next try. Each is still the camera it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_camera_that_hung_is_on_air_again_although_its_backup_has_its_port() {
    if !in_own_process(
        module_path!(),
        "a_moved_camera_that_hung_is_on_air_again_although_its_backup_has_its_port",
    ) {
        return;
    }
    for number in [C, "/dev/video6"] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let c = c_like(&a);
        let engine = Arc::new(engine_with(&fixture, vec![a, c]));
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        // The picked one is at 7-1 here.
        params.input_id = Some(C.into());
        engine.start(params).await.expect("the Start streams C");
        let now = rebind_clock(&engine);
        c_hangs(&engine, &now);
        unplug("7-1");
        plug("6-1", "6", "9", SERIAL, false);
        discovery_lists(&engine, vec![same_serial(number, "6-1")]);
        recovery_pass(&engine);
        unplug("5-1");
        stops_sending(&engine, A);
        plug("7-1", "7", "10", SERIAL, false);
        for _ in 0..12 {
            *now.lock() += Duration::from_secs(5);
            let mut rows = vec![same_serial(number, "6-1"), same_serial(A, "7-1")];
            let open: Vec<_> = open_cameras(&engine).into_iter().map(|own| own.1).collect();
            rows.retain(|row| !open.contains(&row.physical_group_id));
            discovery_lists(&engine, rows);
            recovery_pass(&engine);
        }
        assert_eq!(on_air(&engine).1, "6-1", "the picked one as {number}");
        assert_eq!(open_cameras(&engine).len(), 2, "the picked one as {number}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A camera of another model is passed through, and is lost. Its backup hangs and is unplugged. One with
/// the serial of that backup is plugged in first, so it counts as it. The backup is back at its own port
/// before the next try, and covers. Passthrough resumes and is lost once more: each of the two is open,
/// and the stream waits for the passed through camera only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_and_the_camera_taken_for_it_keep_their_places_beside_passthrough() {
    if !in_own_process(
        module_path!(),
        "a_backup_and_the_camera_taken_for_it_keep_their_places_beside_passthrough",
    ) {
        return;
    }
    const FIRST: &str = "/dev/video5";
    const OWN: &str = "/dev/video6";
    let fixture = Fixture::new();
    bench(fixture.root());
    unplug("5-1");
    plug("7-1", "7", "3", SERIAL, false);
    let cameras = vec![same_serial(C, "7-1"), third(A_NOW, "6")];
    let engine = Arc::new(engine_with(&fixture, cameras));
    let mut params = uvc_start(&dual_codec_device(), "fixed", Some("on"));
    params.input_id = Some(A_NOW.into());
    params.resolution = Some("852x480".into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start passes the third one through");
    engine.force_known_good(params);
    assert_eq!(open_cameras(&engine).len(), 1, "it is passed through");

    discovery_lists(&engine, vec![same_serial(C, "7-1")]);
    a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
    unplug("8-1");
    passthrough_fails(&engine).await;
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    let now = rebind_clock(&engine);
    for _ in 0..60 {
        recovery_pass(&engine);
        *now.lock() += Duration::from_secs(1);
    }
    unplug("7-1");
    plug("5-1", "5", "8", SERIAL, false);
    let first = same_serial(FIRST, "5-1");
    discovery_lists(&engine, vec![first.clone()]);
    recovery_pass(&engine);
    plug("7-1", "7", "9", SERIAL, false);
    discovery_lists(&engine, vec![same_serial(OWN, "7-1"), first.clone()]);
    recovery_pass(&engine);
    assert_eq!(on_air(&engine), (OWN.into(), "7-1".into()));

    discovery_lists(&engine, vec![third("/dev/video7", "9")]);
    settle(&engine);
    assert_eq!(on_air(&engine).1, "8-1");
    engine.passthrough_suspend_tick_at(Instant::now() + Duration::from_secs(60));
    run_queued(&engine).await;
    assert_eq!(open_cameras(&engine).len(), 1, "passthrough is back");
    let both = vec![same_serial(OWN, "7-1"), first];
    discovery_lists(&engine, both.clone());
    recovery_pass(&engine);

    unplug("8-1");
    passthrough_fails(&engine).await;
    let open = |engine: &Engine| -> Vec<_> {
        let mut ports: Vec<_> = open_cameras(engine).into_iter().map(|own| own.1).collect();
        ports.sort();
        ports
    };
    let mut rows = both;
    rows.retain(|row| !open(&engine).contains(&row.physical_group_id));
    discovery_lists(&engine, rows);
    settle(&engine);
    let ports = ["usb:5-1", "usb:7-1"].map(|port| Some(port.to_string()));
    assert_eq!(open(&engine), ports);
    assert_eq!(waiting(&engine).0.len(), 1, "{:?}", waiting(&engine).0);
    engine.stop(None).await.expect("the stream stops");
}

/// The camera at 7-1 answers no try until the engine waits for half a minute between two.
fn c_hangs(engine: &Engine, now: &Arc<parking_lot::Mutex<Instant>>) {
    a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
    stops_sending(engine, C);
    discovery_lists(engine, vec![same_serial(C, "7-1")]);
    for _ in 0..60 {
        recovery_pass(engine);
        *now.lock() += Duration::from_secs(1);
    }
}

/// A change to a size that no camera sends, which is undone.
async fn refused_change(engine: &Arc<Engine>) {
    let refused = serde_json::json!({ "resolution": "1280x720" });
    let refused = engine.change_config(serde_json::from_value(refused).unwrap());
    let refused = refused.await.expect("the change is undone");
    let undone = cerastream_ipc::messages::ConfigChangePhase::Reverted;
    assert_eq!(refused.phase, undone);
}

/// The picked camera is plugged in at its own port again, and has the number `id`.
fn back_at_home(engine: &Engine, id: &str) {
    plug("5-1", "5", "8", SERIAL, false);
    discovery_lists(engine, vec![same_serial(id, "5-1")]);
    settle(engine);
}

/// The camera at `port` is unplugged.
pub(super) fn unplug(port: &str) {
    std::fs::remove_file(root().join("sys/bus/usb/devices").join(port)).unwrap();
    a_on_the_bus(|units| units.retain(|unit| unit.port != port));
}

/// A is passed through, and C has its identity. Discovery lists neither.
async fn passing_through_with_a_twin(fixture: &Fixture) -> Arc<Engine> {
    with_a_twin(fixture, Some("on")).await
}

/// The same, but A is encoded, so C is open too.
async fn encoding_with_a_twin(fixture: &Fixture) -> Arc<Engine> {
    with_a_twin(fixture, None).await
}

async fn with_a_twin(fixture: &Fixture, passthrough: Option<&str>) -> Arc<Engine> {
    let a = bench(fixture.root());
    let c = c_like(&a);
    let engine = Arc::new(engine_with(fixture, vec![a, c]));
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    discovery_lists(&engine, vec![]);
    engine
}
