//! The kernel gives the lowest free number to the camera plugged in next. The first camera
//! is open through libuvc and has no node, so its number is free, and the second one gets it
//! when it is plugged in again. That one keeps its node while it streams, so the first one
//! gets another number when it returns. The stream knows both by the IDs they had.

use super::super::super::capture_resilience_tests::uvc_video;
use super::*;
use crate::engine::capture_rebind::CaptureRebindCtx;

/// The first camera. The engine opens it through libuvc.
fn held(id: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some("FIRST".into()),
        ..uvc_video(id, id, "video/x-h264")
    }
}

/// The camera behind each open ID, `[ID, serial]`: the one libuvc opened, or the one on the
/// node it was opened by. The test's opener would open a busy node again.
fn behind(matrix: &Matrix, nodes: &[DiscoveredDevice]) -> Vec<[String; 2]> {
    let inner = matrix.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let known = |id: &str| session.cameras.place(id).unwrap().camera().unwrap();
    let mut cameras: Vec<_> = session
        .legs
        .iter()
        .filter(|leg| leg.is_capture)
        .map(|leg| {
            let path = &known(&leg.id).path;
            let on_node = || nodes.iter().find(|node| node.path == *path);
            let camera = leg.held_device.as_deref().or_else(on_node);
            let camera = camera.unwrap_or_else(|| panic!("{} has no camera on {path:?}", leg.id));
            [leg.id.clone(), camera.serial.clone().unwrap()]
        })
        .collect();
    cameras.sort();
    cameras
}

/// Each row of `list-devices`, `[ID, node]`.
fn listed(matrix: &Matrix) -> Vec<[String; 2]> {
    let devices = matrix.engine.list_devices_result().devices.into_iter();
    let mut rows: Vec<_> = devices.map(|row| [row.input_id, row.device_path]).collect();
    rows.sort();
    rows
}

fn ids<const N: usize>(rows: [[&str; 2]; N]) -> Vec<[String; 2]> {
    rows.map(|row| row.map(String::from)).to_vec()
}

/// Recovery passes over `rows` until exactly `open` are open. An old leg can take more than
/// one pass to let go.
pub(super) fn open_until<'a>(
    matrix: &Matrix,
    rows: &[DiscoveredDevice],
    open: &[&'a str],
) -> Pictures<'a> {
    let deadline = Instant::now() + Duration::from_secs(5);
    *matrix.engine.device_registry.lock().unwrap() = registry(rows.to_vec());
    let mut pictures = Pictures::default();
    // A replacement can keep the old ID. Process the new list even when
    // the set of IDs already matches.
    while !pictures.pass(matrix, rows, open) || legs(matrix) != open {
        let now = legs(matrix);
        assert!(Instant::now() < deadline, "{now:?} open, not {open:?}");
    }
    pictures
}

/// Both cameras are live, and the second one, `b-cam`, has the first one's number.
fn traded(layout: bool, seen_gone: bool) -> Matrix {
    let mut matrix = Matrix::streaming(vec![held("a-cam"), second("b-cam")], "a-cam");
    if layout {
        matrix.composition();
        let running = matrix.engine.inner.lock().current_params.clone().unwrap();
        matrix.engine.force_known_good(running);
    }
    matrix.registry(vec![second("b-cam")]);
    assert_eq!(legs(&matrix), ["a-cam", "b-cam"], "libuvc holds the first");
    // Discovery can miss a quick replug: the new number is all it shows.
    matrix.registry(if seen_gone {
        vec![]
    } else {
        vec![second("a-cam")]
    });
    assert_eq!(legs(&matrix), ["a-cam"], "seen gone: {seen_gone}");
    open_until(&matrix, &[second("a-cam")], &["a-cam", "b-cam"]);
    matrix
}

const OWN: [[&str; 2]; 2] = [["a-cam", "FIRST"], ["b-cam", "SECOND"]];

#[test]
fn silent_first_return_on_a_traded_number() {
    let mut matrix = traded(true, true);
    unplug_first(&mut matrix);
    let nodes = [second("a-cam"), held("b-cam")];
    let silent = silence_first_open(&matrix, "a-cam");
    let pictures = open_until(&matrix, &nodes, &["a-cam", "b-cam"]);
    assert!(silent.load(Ordering::Relaxed));
    assert!(pictures.misses.contains_key("a-cam"));
    assert_eq!(behind(&matrix, &nodes), ids(OWN));
    both_named(&matrix, "a-cam");
}

fn both_named(matrix: &Matrix, first: &str) {
    let named = named(matrix);
    assert!(
        named.iter().all(|layout| *layout == [first, "b-cam"]),
        "{named:?}"
    );
}

/// The first one is unplugged. The second one stays, on its node.
fn unplug_first(matrix: &mut Matrix) {
    matrix.error("a-cam");
    for _ in 0..3 {
        matrix.registry(vec![second("a-cam")]);
        assert_eq!(legs(matrix), ["b-cam"], "opened a second time");
    }
    assert_eq!(
        behind(matrix, &[second("a-cam")]),
        ids([["b-cam", "SECOND"]])
    );
}

#[test]
fn a_second_camera_on_the_live_first_ones_number_comes_back() {
    for layout in [false, true] {
        for seen_gone in [true, false] {
            let matrix = traded(layout, seen_gone);
            let nodes = [second("a-cam")];
            assert_eq!(behind(&matrix, &nodes), ids(OWN));
            assert_eq!(listed(&matrix).len(), 2, "each camera has a row");
            assert!(listed(&matrix).contains(&["b-cam", "a-cam"].map(String::from)));
            if layout {
                both_named(&matrix, "a-cam");
            }
        }
    }
}

/// The number the first one really gets: 0 is in use now, and 2 is free.
#[test]
fn a_first_camera_back_on_the_second_ones_old_number_is_opened_as_itself() {
    for layout in [false, true] {
        let mut matrix = traded(layout, true);
        unplug_first(&mut matrix);
        let nodes = [second("a-cam"), held("b-cam")];
        *matrix.engine.device_registry.lock().unwrap() = registry(nodes.to_vec());
        let own = ids([["a-cam", "b-cam"], ["b-cam", "a-cam"]]);
        assert_eq!(listed(&matrix), own, "layout: {layout}");
        // The layout rebuilds its second camera too, once the first one is back.
        open_until(&matrix, &nodes, &["a-cam", "b-cam"]);
        for _ in 0..3 {
            matrix.registry(vec![second("a-cam")]);
            assert_eq!(behind(&matrix, &nodes), ids(OWN), "layout: {layout}");
        }
        if layout {
            both_named(&matrix, "a-cam");
            let inner = matrix.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert!(!session.composition.as_ref().unwrap().is_down());
        }
    }
}

/// The first one gets a number nobody had. The second one streams on, and gives the program
/// back only once the first one has been there for the usual time.
#[test]
fn a_first_camera_back_on_a_third_number_leaves_the_second_one_open() {
    let mut matrix = traded(false, true);
    unplug_first(&mut matrix);
    let source = |matrix: &Matrix| {
        let inner = matrix.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let leg = session.legs.iter().find(|leg| leg.id == "b-cam");
        let source = leg.expect("the second camera is closed").elements[0].clone();
        (source, session.active.clone())
    };
    let before = source(&matrix);
    assert_eq!(before.1, "b-cam");
    let nodes = [second("a-cam"), held("c-cam")];
    open_until(&matrix, &nodes, &["b-cam", "c-cam"]);
    for _ in 0..3 {
        matrix.registry(vec![second("a-cam")]);
        assert_eq!(source(&matrix), before, "closed, or off air at once");
    }
    {
        let mut inner = matrix.engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        let back = ctx.committed_at.get_mut("c-cam").unwrap();
        *back = back
            .checked_sub(Duration::from_millis(RESUME_STABLE_DWELL_MS))
            .unwrap();
    }
    matrix.registry(vec![second("a-cam")]);
    assert_eq!(source(&matrix), (before.0, "c-cam".into()));
    assert_eq!(
        behind(&matrix, &nodes),
        ids([["b-cam", "SECOND"], ["c-cam", "FIRST"]])
    );
}

/// The layout opens its second camera again once the first one is back. Nothing else uses
/// the number that one has by now, so its ID follows it there.
#[test]
fn a_layout_whose_first_camera_is_back_on_a_third_number_has_both() {
    let mut matrix = traded(true, true);
    unplug_first(&mut matrix);
    let nodes = [second("a-cam"), held("c-cam")];
    open_until(&matrix, &nodes, &["a-cam", "c-cam"]);
    matrix.registry(vec![second("a-cam")]);
    assert_eq!(
        behind(&matrix, &nodes),
        ids([["a-cam", "SECOND"], ["c-cam", "FIRST"]])
    );
    let named = named(&matrix);
    assert!(
        named.iter().all(|layout| *layout == ["c-cam", "a-cam"]),
        "{named:?}"
    );
}

/// After 2 seconds without its first camera the layout is rebuilt on the second one alone,
/// which is plugged in all along. `back` is the number the first one gets.
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_falls_back_to_the_second_camera_not_to_black() {
    for (back, id) in [("b-cam", "a-cam"), ("c-cam", "c-cam")] {
        for during in [false, true] {
            let mut matrix = traded(true, true);
            unplug_first(&mut matrix);
            let nodes = [second("a-cam"), held(back)];
            if during {
                *matrix.engine.device_registry.lock().unwrap() = registry(nodes.to_vec());
            }
            matrix.suspend_to_second().await;
            let alone = ids([["b-cam", "SECOND"]]);
            assert_eq!(behind(&matrix, &nodes), alone, "{back}, during: {during}");
            matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
            let mut open = [id, "b-cam"];
            open.sort_unstable();
            open_until(&matrix, &nodes, &open);
            matrix.registry(vec![second("a-cam")]);
            let mut both = ids([[id, "FIRST"], ["b-cam", "SECOND"]]);
            both.sort();
            assert_eq!(behind(&matrix, &nodes), both, "{back}, during: {during}");
            assert_resumes(&matrix, id, "b-cam");
        }
    }
}

/// The black picture after a failed resume knows no camera. The next try to leave it does.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_resume_does_not_forget_which_camera_is_which() {
    let mut matrix = traded(true, true);
    unplug_first(&mut matrix);
    matrix.suspend_to_second().await;
    let nodes = [second("a-cam"), held("b-cam")];
    open_until(&matrix, &nodes, &["a-cam", "b-cam"]);
    assert_resumes(&matrix, "a-cam", "b-cam");
    let harbor = standby_only_projection(&request("a-cam"), None);
    let refused = EngineError::Internal("refused".into());
    matrix.internal_factory(Arc::new(Mutex::new(vec![Err(refused), Ok(harbor)])));
    let handle = tokio::runtime::Handle::current();
    matrix.engine.internal_transition_tick(&handle);
    matrix.await_transition().await;
    let own = ids([["a-cam", "b-cam"], ["b-cam", "a-cam"]]);
    assert_eq!(listed(&matrix), own, "on black");
    matrix.run_suspend().await;
    assert_eq!(behind(&matrix, &nodes), ids([["b-cam", "SECOND"]]));
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    open_until(&matrix, &nodes, &["a-cam", "b-cam"]);
    assert_eq!(behind(&matrix, &nodes), ids(OWN));
    assert_resumes(&matrix, "a-cam", "b-cam");
}

/// A third camera gets the number the second one is known by. The second one stays, and the
/// third is listed under its own name. Once the second one is unplugged, it takes its place.
#[test]
fn a_third_camera_takes_the_second_ones_place_only_once_that_is_unplugged() {
    let third = DiscoveredDevice {
        serial: Some("THIRD".into()),
        ..camera("b-cam", "image/jpeg")
    };
    for layout in [false, true] {
        let matrix = traded(layout, true);
        let nodes = [second("a-cam"), third.clone()];
        for _ in 0..3 {
            matrix.registry(nodes.to_vec());
            assert_eq!(behind(&matrix, &nodes), ids(OWN), "layout: {layout}");
        }
        let rows = listed(&matrix);
        assert_eq!(rows.len(), 3, "{rows:?}");
        for row in [["b-cam", "a-cam"], ["serial:THIRD", "b-cam"]] {
            assert!(rows.contains(&row.map(String::from)), "{rows:?}");
        }
        let alone = [third.clone()];
        open_until(&matrix, &alone, &["a-cam", "b-cam"]);
        assert_eq!(
            behind(&matrix, &alone),
            ids([["a-cam", "FIRST"], ["b-cam", "THIRD"]])
        );
    }
}

/// A layout that is built anew notes which node each ID stands for.
#[test]
fn a_rebuilt_layout_knows_the_node_behind_each_id() {
    let matrix = traded(false, true);
    let build = {
        let inner = matrix.engine.inner.lock();
        let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
        ctx.builds["a-cam"].clone()
    };
    let on = |id: &str, node: DiscoveredDevice| DiscoveredDevice {
        id: id.into(),
        ..node
    };
    let routes = [on("a-cam", held("b-cam")), on("b-cam", second("a-cam"))];
    let routes = routes.map(|camera| (camera, build.clone())).to_vec();
    let (_, cameras) = CaptureRebindCtx::for_routes(routes, Default::default(), &[]);
    let nodes = [("a-cam", "b-cam"), ("b-cam", "a-cam")];
    for (id, node) in nodes {
        let camera = cameras.place(id).unwrap().camera().unwrap();
        assert_eq!(camera.path.as_deref(), Some(node));
    }
}

/// The second and the third camera share a hub, which is unplugged and plugged in again. The
/// second one gets the first one's number, and gives no picture. The third one gets the
/// second one's, and is opened and listed all the same, whichever discovery lists first.
#[test]
fn a_camera_on_the_number_of_a_waiting_one_is_not_left_out() {
    let third = |id: &str| DiscoveredDevice {
        serial: Some("THIRD".into()),
        ..camera(id, "image/jpeg")
    };
    for [a, b, c] in [["a-cam", "b-cam", "c-cam"], ["c-cam", "a-cam", "b-cam"]] {
        let matrix = Matrix::streaming(vec![held(a), second(b), third(c)], a);
        matrix.registry(vec![second(b), third(c)]);
        assert_eq!(legs(&matrix), ["a-cam", "b-cam", "c-cam"]);
        let build = matrix.engine.test_leg_realizer.lock().clone().unwrap();
        let realizer = move |pipeline: &_, switch: &_, id: &str, index| {
            if id == b {
                return Ok(None);
            }
            build(pipeline, switch, id, index)
        };
        matrix.engine.set_test_leg_realizer(Arc::new(realizer));
        open_until(&matrix, &[], &[a]);

        let nodes = [second(a), third(b)];
        let mut open = [a, c];
        open.sort_unstable();
        open_until(&matrix, &nodes, &open);
        let mut own = ids([[a, "FIRST"], [c, "THIRD"]]);
        own.sort();
        assert_eq!(behind(&matrix, &nodes), own);
        let mut rows = ids([[a, a], [b, a], [c, b]]);
        rows.sort();
        assert_eq!(listed(&matrix), rows);
    }
}
