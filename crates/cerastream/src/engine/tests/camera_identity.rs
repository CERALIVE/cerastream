use super::*;
use crate::engine::capture_resilience::{plan_rejoins, ActiveIntent, StartOrigin};
use crate::engine::STANDBY_LEG_ID;
use cerastream_core::sources::stable_identity;

fn camera(path: &str, serial: &str) -> DiscoveredDevice {
    let mut device = video_with_ids("USB Capture", path, "0x1234", "0x5678");
    device.serial = Some(serial.into());
    device
}

#[test]
fn a_reused_node_does_not_override_a_known_identity() {
    let intent = ActiveIntent {
        id: "old".into(),
        stable_id: Some("A".into()),
    };
    assert!(!intent.matches("old", Some("B")));
    assert!(intent.matches("old", None));
    assert!(intent.matches("new", Some("A")));
}

#[test]
fn plan_only_one_rejoin_for_the_returning_camera() {
    let lost = ["old".to_string()];
    let returned = ("new".to_string(), Some("A".to_string()));
    let other = ("old".to_string(), Some("B".to_string()));
    let unknown = ("old".to_string(), None);
    let plan = |rows: &[(String, Option<String>)]| {
        plan_rejoins(&lost, rows, |_| Some("A".into()), |_| true)
    };
    assert!(plan(std::slice::from_ref(&other)).is_empty());
    assert!(plan(&[returned.clone(), ("another".into(), Some("A".into()))]).is_empty());
    for first in [other, unknown.clone()] {
        let jobs = plan(&[first, returned.clone()]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].present_id, "new");
        assert_eq!(jobs[0].cleared_degraded_id.as_deref(), Some("old"));
    }
    assert_eq!(plan(&[unknown])[0].present_id, "old");
    let jobs = plan(&[("old".into(), Some("A".into())), returned]);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].present_id, "old");
}

#[test]
fn a_swap_does_not_cross_wire_two_reserved_routes() {
    let jobs = plan_rejoins(
        &["0".into(), "1".into()],
        &[
            ("0".into(), Some("B".into())),
            ("1".into(), Some("A".into())),
        ],
        |id| Some(if id == "0" { "A" } else { "B" }.into()),
        |_| true,
    );
    assert!(jobs.is_empty(), "{jobs:?}");
}

#[test]
fn a_new_occupant_between_ticks_cannot_inherit_the_selected_route() {
    gst::init().unwrap();
    let (engine, _) = streaming_engine(vec![camera("/dev/video0", "A")]);
    let other = camera("/dev/video0", "B");
    *engine.device_registry.lock().unwrap() = registry(vec![other.clone()]);
    {
        let inner = engine.inner.lock();
        assert!(crate::engine::rate_adapt::capture_loss_observed(
            &engine,
            inner.session.as_ref().unwrap(),
            "/dev/video0"
        ));
    }
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, STANDBY_LEG_ID);
        assert_eq!(session.degraded_inputs, ["/dev/video0"]);
        assert!(session.leg_pad("/dev/video0").is_none());
    }
    *engine.device_registry.lock().unwrap() = registry(vec![other, camera("/dev/video2", "A")]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "/dev/video2");
        assert!(session.leg_pad("/dev/video0").is_none());
        assert!(session.degraded_inputs.is_empty());
    }
    teardown_live_session(&engine);
}

#[test]
fn sparse_discovery_does_not_erase_a_saved_serial() {
    gst::init().unwrap();
    let selected = camera("usb", "A");
    let (engine, _) = streaming_engine(vec![selected.clone()]);
    *engine.device_registry.lock().unwrap() = registry(vec![]);
    engine.capture_rebind_tick();
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "usb");
        assert_eq!(
            session.rebind.as_ref().unwrap().identities["usb"],
            stable_identity(&selected)
        );
    }
    teardown_live_session(&engine);
}

#[test]
fn a_replacement_during_the_probe_cannot_exit_standby() {
    gst::init().unwrap();
    for row in [
        camera("usb", "A"),
        DiscoveredDevice::video("USB Capture", "usb"),
    ] {
        let (engine, _) = streaming_engine(vec![camera("usb", "A")]);
        *engine.device_registry.lock().unwrap() = registry(vec![]);
        engine.capture_rebind_tick();
        let devices = engine.device_registry();
        engine.set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let leg = realize_fake_playable(pipeline, switch, id, index)?;
            *devices.lock().unwrap() = registry(vec![camera("usb", "B")]);
            Ok(Some(leg))
        }));
        *engine.device_registry.lock().unwrap() = registry(vec![row]);
        engine.capture_rebind_tick();
        {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert_eq!(session.active, STANDBY_LEG_ID);
            assert_eq!(session.degraded_inputs, ["usb"]);
            assert!(session.leg_pad("usb").is_none());
        }
        teardown_live_session(&engine);
    }
}

#[test]
fn a_suspended_passthrough_camera_cannot_be_replaced_by_node_reuse() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let selected = camera("usb", "A");
    engine.inner.lock().intent.suspended_camera = Some(Box::new(selected.clone()));
    engine.inner.lock().change_in_flight = true;
    *engine.device_registry.lock().unwrap() = registry(vec![camera("usb", "B")]);
    let cameras = engine.start_cameras(StartOrigin::Internal, None);
    let (lost, open) = engine.split_lost(StartOrigin::Internal, &cameras);
    assert_eq!(lost.as_deref(), Some("usb"));
    assert!(open.is_empty());
    assert_eq!(stable_identity(&cameras[0]), stable_identity(&selected));
}

#[test]
fn a_live_libuvc_leg_still_owns_its_camera_after_node_reuse() {
    gst::init().unwrap();
    let selected = camera("usb", "A");
    let (engine, _) = streaming_engine(vec![selected.clone()]);
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let leg = session.legs.iter_mut().find(|leg| leg.id == "usb").unwrap();
        leg.held_device = Some(Box::new(selected));
    }
    *engine.device_registry.lock().unwrap() = registry(vec![camera("usb", "B")]);
    engine.capture_rebind_tick();
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "usb");
        assert!(session.degraded_inputs.is_empty());
        assert!(!crate::engine::rate_adapt::capture_loss_observed(
            &engine, session, "usb"
        ));
    }
    teardown_live_session(&engine);
}

#[test]
fn an_operator_can_select_the_replacement_while_passthrough_is_suspended() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let replacement = camera("usb", "B");
    engine.inner.lock().intent.suspended_camera = Some(Box::new(camera("usb", "A")));
    engine.inner.lock().change_in_flight = true;
    *engine.device_registry.lock().unwrap() = registry(vec![replacement.clone()]);
    let cameras = engine.start_cameras(StartOrigin::Operator, None);
    let (lost, open) = engine.split_lost(StartOrigin::Operator, &cameras);
    assert!(lost.is_none());
    assert_eq!(open.len(), 1);
    assert_eq!(stable_identity(&open[0]), stable_identity(&replacement));
}

#[test]
fn a_held_camera_can_return_to_air_after_its_released_node_is_reused() {
    gst::init().unwrap();
    let selected = camera("/dev/video0", "A");
    let backup = camera("/dev/video2", "Z");
    let (engine, _) = streaming_engine(vec![selected.clone(), backup.clone()]);
    *engine.device_registry.lock().unwrap() = registry(vec![backup.clone()]);
    engine.capture_rebind_tick();
    *engine.device_registry.lock().unwrap() = registry(vec![selected.clone(), backup.clone()]);
    engine.capture_rebind_tick();
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        assert_eq!(session.active, "/dev/video2");
        let leg = session
            .legs
            .iter_mut()
            .find(|leg| leg.id == "/dev/video0")
            .unwrap();
        leg.held_device = Some(Box::new(selected));
        let ctx = session.rebind.as_mut().unwrap();
        let due = ctx.committed_at["/dev/video0"] + Duration::from_secs(3);
        ctx.test_clock = Some(Arc::new(move || due));
    }
    *engine.device_registry.lock().unwrap() = registry(vec![camera("/dev/video0", "B"), backup]);
    engine.capture_rebind_tick();
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().active,
        "/dev/video0"
    );
    teardown_live_session(&engine);
}

#[test]
fn a_sparse_row_does_not_erase_the_suspended_camera_identity() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let selected = camera("usb", "A");
    engine.inner.lock().intent.suspended_camera = Some(Box::new(selected.clone()));
    engine.inner.lock().change_in_flight = true;
    *engine.device_registry.lock().unwrap() =
        registry(vec![DiscoveredDevice::video("USB Capture", "usb")]);
    let cameras = engine.start_cameras(StartOrigin::Internal, None);
    assert_eq!(stable_identity(&cameras[0]), stable_identity(&selected));
}
