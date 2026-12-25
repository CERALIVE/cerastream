//! When a camera may take another one's place: once that one is unplugged, and never while it
//! is live.

use super::*;
use crate::engine::capture_resilience::recovery_lanes::REPROMOTE_DWELL_MS;
use crate::engine::capture_resilience::ActiveIntent;

fn unit(id: &str, serial: &str, port: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some(serial.into()),
        physical_group_id: Some(format!("usb:{port}")),
        ..camera(id, "image/jpeg")
    }
}

/// The pick and the backup are both unplugged. Whichever camera comes first under the pick's
/// number is on air in its place: the backup, or one that is new to the stream. If it is the
/// backup, the pick is still waited for, under its identity.
#[test]
fn a_camera_on_an_unplugged_ones_number_takes_over() {
    for (serial, port, waiting) in [
        ("SECOND", "1-2", "serial:FIRST"),
        ("THIRD", "1-3", "b-cam"),
        ("FIRST", "1-3", "b-cam"),
    ] {
        let stream = vec![
            unit("a-cam", "FIRST", "1-1"),
            unit("b-cam", "SECOND", "1-2"),
        ];
        let matrix = Matrix::streaming(stream, "a-cam");
        matrix.registry(vec![]);
        matrix.registry(vec![unit("a-cam", serial, port)]);
        let inner = matrix.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "a-cam", "{serial}");
        assert_eq!(session.degraded_inputs, [waiting], "{serial}");
        let on_air = &session.rebind.as_ref().unwrap().identities["a-cam"];
        assert_eq!(*on_air, Some(format!("serial:{serial}")));
    }
}

/// The backup reports the pick's serial, as two cameras of one model can. It drops out and
/// returns, and the pick, live all along, stays on air.
#[test]
fn a_twin_that_returns_as_the_backup_does_not_replace_the_live_pick() {
    let pair = || vec![unit("a-cam", "FIRST", "1-1"), unit("b-cam", "FIRST", "1-2")];
    let matrix = Matrix::streaming(pair(), "a-cam");
    let (start, clock) = matrix.clock();
    matrix.registry(vec![pair().remove(0)]);
    matrix.registry(pair());
    for dwells in [1, 2] {
        matrix.tick_at(start, &clock, dwells * REPROMOTE_DWELL_MS);
    }
    let inner = matrix.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    assert!(session.degraded_inputs.is_empty(), "the backup is back");
    assert_eq!(session.active, "a-cam");
}

/// The pick's twin dropped out and is back, as the second backup. When the pick stops sending,
/// the first backup is on air, and stays there. The pick is still the pick once it is back.
#[test]
fn a_twin_among_the_backups_does_not_become_the_pick() {
    let pick = |id: &str| unit(id, "FIRST", "1-1");
    let backup = || unit("b-cam", "SECOND", "1-2");
    let twin = || unit("c-cam", "FIRST", "1-3");
    let mut matrix = Matrix::streaming(vec![pick("a-cam"), backup(), twin()], "a-cam");
    let (start, clock) = matrix.clock();
    matrix.registry(vec![pick("a-cam"), backup()]);
    matrix.registry(vec![pick("a-cam"), backup(), twin()]);
    let active = |matrix: &Matrix| {
        let inner = matrix.engine.inner.lock();
        inner.session.as_ref().unwrap().active.clone()
    };
    *matrix.engine.device_registry.lock().unwrap() = registry(vec![backup(), twin()]);
    matrix.error("a-cam");
    for dwells in [1, 2] {
        matrix.tick_at(start, &clock, dwells * REPROMOTE_DWELL_MS);
    }
    assert_eq!(active(&matrix), "b-cam", "the pick is waited for");
    matrix.registry(vec![backup(), twin(), pick("d-cam")]);
    for dwells in [3, 4] {
        matrix.tick_at(start, &clock, dwells * REPROMOTE_DWELL_MS);
    }
    assert_eq!(active(&matrix), "d-cam", "the pick is back");
}

/// The pick is back under a new number. Any other camera can get the old one, so nothing the
/// stream stored may still name it.
#[test]
fn every_stored_name_follows_a_renumbered_camera() {
    let second = || unit("b-cam", "SECOND", "1-2");
    let matrix = Matrix::streaming(vec![unit("a-cam", "FIRST", "1-1"), second()], "a-cam");
    let old = || Some("a-cam".to_string());
    {
        let mut inner = matrix.engine.inner.lock();
        inner.current_params = Some(request("a-cam"));
        inner.intent.on_operator_start(request("a-cam"));
        inner.intent.suspended_input_id = old();
        inner.rate_adapt_origin = Some(ActiveIntent {
            id: "a-cam".into(),
            stable_id: None,
        });
        let generation = inner.counter;
        let restore = &mut inner.intent;
        restore.set_pending_rate_restore(request("a-cam"), generation, "a-cam".into());
    }
    matrix.engine.force_known_good(request("a-cam"));
    matrix.registry(vec![second()]);
    matrix.registry(vec![second(), unit("c-cam", "FIRST", "1-1")]);

    let proven = matrix.engine.known_good.lock().confirmed_target().unwrap();
    let inner = matrix.engine.inner.lock();
    let queued = inner.intent.pending.as_ref().unwrap();
    for (name, id) in [
        ("running", &inner.current_params.as_ref().unwrap().input_id),
        (
            "asked for",
            &inner.intent.intended.as_ref().unwrap().input_id,
        ),
        ("proven", &proven.params.input_id),
        ("owner of the proven mode", &proven.mode_owner),
        ("queued", &queued.projection.input_id),
        ("restored by it", &queued.restore_input_id),
        ("suspended", &inner.intent.suspended_input_id),
        (
            "adapted from",
            &inner.rate_adapt_origin.as_ref().map(|pick| pick.id.clone()),
        ),
    ] {
        assert_eq!(id.as_deref(), Some("c-cam"), "{name}");
    }
}

/// Picking a camera means the one `list-devices` shows under that number. Moving the inset
/// does not pick its camera again.
#[test]
fn a_layout_edit_that_keeps_its_second_camera_picks_none() {
    use crate::engine::change_policy::picked_cameras;

    let layout =
        |second: &str| serde_json::json!({"secondary_input_id": second, "layout": "pip-top-left"});
    let mut base = request("a-cam");
    base.composition = serde_json::from_value(layout("b-cam")).unwrap();
    for (delta, picks) in [
        (serde_json::json!({"framerate": 25}), vec![]),
        (serde_json::json!({"input_id": "a-cam"}), vec!["a-cam"]),
        (serde_json::json!({"composition": layout("b-cam")}), vec![]),
        (
            serde_json::json!({"composition": layout("c-cam")}),
            vec!["c-cam"],
        ),
    ] {
        let edit = serde_json::from_value(delta.clone()).unwrap();
        assert_eq!(picked_cameras(&base, &edit), picks, "{delta}");
    }
}
