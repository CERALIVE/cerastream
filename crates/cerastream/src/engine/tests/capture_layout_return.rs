//! The cameras of a live layout are lost and return, the first one under its old number or
//! under another one. An ID follows the number, so the layout has to follow it too.

use super::*;
use crate::engine::composition_suspend::RESUME_STABLE_DWELL_MS;
use crate::engine::held_devices::Rebuild;

const IDS: [&str; 2] = ["a-cam", "a-renumbered"];

fn silence_first_open(matrix: &Matrix, target: &'static str) -> Arc<AtomicBool> {
    let realize = matrix.engine.test_leg_realizer.lock().clone().unwrap();
    let silent = Arc::new(AtomicBool::new(false));
    let used = Arc::clone(&silent);
    matrix
        .engine
        .set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let leg = realize(pipeline, switch, id, index)?;
            if id == target && !used.swap(true, Ordering::Relaxed) {
                leg.as_ref()
                    .unwrap()
                    .sink_pad
                    .peer()
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
                    .unwrap();
            }
            Ok(leg)
        }));
    silent
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_first_return_of_the_renumbered_main() {
    let matrix = layout();
    matrix.registry(vec![second("b-cam")]);
    matrix.suspend_to_second().await;
    let silent = silence_first_open(&matrix, "a-renumbered");
    let pictures = rejoin(
        &matrix,
        vec![first("a-renumbered"), second("b-cam")],
        &["a-renumbered"],
    );
    assert!(silent.load(Ordering::Relaxed));
    assert!(pictures.misses.contains_key("a-renumbered"));
    assert_resumes(&matrix, "a-renumbered", "b-cam");
}

// A miss belongs to the old route, but only the new ID can prove the
// picture. Count each camera independently, without advancing its clock.
#[derive(Default)]
struct Pictures<'a> {
    misses: std::collections::BTreeMap<&'a str, u32>,
}

impl<'a> Pictures<'a> {
    fn pass(&mut self, matrix: &Matrix, rows: &[DiscoveredDevice], ids: &[&'a str]) -> bool {
        use crate::engine::capture_resilience::REBIND_ATTEMPT_BUDGET;
        use cerastream_ipc::error::CaptureCause;

        // A rebuild can already have opened a survivor. A returning main
        // can also retire an old inset pad, leaving its open to the next pass.
        let before: std::collections::BTreeMap<_, _> = {
            let inner = matrix.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session
                .legs
                .iter()
                .filter(|leg| leg.is_capture)
                .map(|leg| (leg.id.clone(), leg.sink_pad.clone()))
                .collect()
        };
        matrix.engine.settled_rebind_tick();
        let (_, returns) = matrix.engine.returning_cameras(rows.to_vec());
        let inner = matrix.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let ctx = session.rebind.as_ref().unwrap();
        let mut ready = true;
        for &id in ids {
            if let Some(leg) = session
                .legs
                .iter()
                .find(|leg| leg.is_capture && leg.id == id)
            {
                assert!(
                    before.get(id) == Some(&leg.sink_pad) || ctx.committed_at.contains_key(id),
                    "{id} reopened without a commit"
                );
                continue;
            }
            let route = returns.place_of(id).unwrap_or(id);
            ready = false;
            if before.contains_key(route) && !ctx.capture_causes.contains_key(route) {
                assert!(
                    session.cameras.is_lost(route),
                    "old pad still active: {route}"
                );
                continue;
            }
            let count = self.misses.entry(id).or_default();
            *count += 1;
            assert_eq!(
                ctx.capture_causes.get(route),
                Some(&CaptureCause::NoSignal),
                "{id} via {route}"
            );
            assert_eq!(ctx.lanes[route].fast_attempts, *count, "{id} via {route}");
            assert!(*count < REBIND_ATTEMPT_BUDGET, "{id} never sent a picture");
        }
        ready
    }
}

fn rejoin<'a>(matrix: &Matrix, rows: Vec<DiscoveredDevice>, ids: &[&'a str]) -> Pictures<'a> {
    *matrix.engine.device_registry.lock().unwrap() = registry(rows.clone());
    let mut pictures = Pictures::default();
    while !pictures.pass(matrix, &rows, ids) {}
    pictures
}

fn first(id: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some("FIRST".into()),
        ..camera(id, "image/jpeg")
    }
}

fn second(id: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        serial: Some("SECOND".into()),
        ..camera(id, "image/jpeg")
    }
}

/// A live layout of a-cam and b-cam, on proven settings.
fn layout() -> Matrix {
    let mut matrix = Matrix::streaming(vec![first("a-cam"), second("b-cam")], "a-cam");
    matrix.composition();
    let running = matrix.engine.inner.lock().current_params.clone().unwrap();
    matrix.engine.force_known_good(running);
    matrix
}

fn legs(matrix: &Matrix) -> Vec<String> {
    let inner = matrix.engine.inner.lock();
    let legs = &inner.session.as_ref().unwrap().legs;
    let mut ids: Vec<_> = legs.iter().filter(|leg| leg.is_capture).collect();
    ids.sort_by(|left, right| left.id.cmp(&right.id));
    ids.iter().map(|leg| leg.id.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_suspend_only_rebuilds_while_the_layout_is_down() {
    delayed_loss(TransitionKind::Suspend).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_adapt_only_rebuilds_while_the_backup_is_on_air() {
    delayed_loss(TransitionKind::Adapt).await;
}

fn queue_after_dwell(engine: &Engine, composed: bool) {
    if composed {
        crate::engine::composition_suspend::composition_suspend_tick_at(
            &mut engine.inner.lock(),
            Instant::now() + Duration::from_secs(3),
        );
    } else {
        let since = engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .automatic_failover
            .as_ref()
            .unwrap()
            .since;
        engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    }
}

async fn delayed_loss(kind: TransitionKind) {
    for (recovered, lost_again) in [(false, false), (true, false), (true, true)] {
        let composed = kind == TransitionKind::Suspend;
        let mut matrix = if composed { layout() } else { slower_backup() };
        let engine = Arc::clone(&matrix.engine);
        let (a, b) = {
            let devices = engine.device_registry_guard();
            (
                devices.get("a-cam").unwrap().clone(),
                devices.get("b-cam").unwrap().clone(),
            )
        };
        if !composed {
            failover_policy(&matrix, FailoverRatePolicy::Adapt);
        }
        matrix.registry(vec![b.clone()]);
        queue_after_dwell(&engine, composed);
        let (original, projection) = {
            let inner = engine.inner.lock();
            let pending = inner
                .intent
                .pending
                .as_ref()
                .expect("loss queued a transition");
            assert_eq!(pending.kind, kind);
            (
                inner.session.as_ref().unwrap().pipeline.clone(),
                pending.projection.clone(),
            )
        };
        let builds = Arc::new(Mutex::new(vec![Ok(projection)]));
        matrix.internal_factory(Arc::clone(&builds));
        if recovered {
            let (start, clock) = matrix.clock();
            rejoin(&matrix, vec![a.clone(), b.clone()], &["a-cam"]);
            if composed {
                // The second pass replaces the inset's stale pad.
                rejoin(&matrix, vec![a, b.clone()], &["b-cam"]);
                // Matrix::composition pins a fallbackswitch to the primary
                // pad. Unlike a compositor it cannot follow a new sink_0.
                let inner = engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                let layout = session.composition.as_ref().unwrap();
                assert!(!layout.is_down());
                let primary = session
                    .legs
                    .iter()
                    .find(|leg| leg.id == layout.primary_input_id)
                    .unwrap();
                assert_ne!(
                    Some(&primary.sink_pad),
                    matrix.compositor_primary_pad.as_ref()
                );
                layout
                    .element
                    .set_property("active-pad", Some(&primary.sink_pad));
            } else {
                matrix.tick_at(start, &clock, 3000);
            }
            assert_eq!(legs(&matrix), ["a-cam", "b-cam"]);
            matrix.assert_capture(CaptureState::Normal, "a-cam", &[]);
            matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
        }
        if lost_again {
            matrix.registry(vec![b]);
        }
        // Only now let the supervision loop dispatch the queued work.
        engine.internal_transition_tick(&tokio::runtime::Handle::current());
        matrix.await_transition().await;
        assert!(engine.inner.lock().intent.pending.is_none());
        let current = engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .pipeline
            .clone();
        if recovered {
            assert_eq!(
                current, original,
                "stale {kind:?} retired the recovered graph"
            );
            assert_eq!(builds.lock().unwrap().len(), 1);
            if !lost_again {
                matrix.checkpoint(CaptureState::Normal, "a-cam", &[]);
                continue;
            }
            // A second loss must earn its own grace or dwell, even on the same camera.
            queue_after_dwell(&engine, composed);
            assert_eq!(
                engine.inner.lock().intent.pending.as_ref().unwrap().kind,
                kind
            );
            assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
            matrix.await_transition().await;
            assert_ne!(
                engine.inner.lock().session.as_ref().unwrap().pipeline,
                original
            );
        } else {
            assert_ne!(current, original);
        }
        assert!(builds.lock().unwrap().is_empty());
        matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    }
}

#[test]
fn a_first_camera_back_within_the_grace_resumes_its_layout() {
    for id in IDS {
        let matrix = layout();
        matrix.registry(vec![second("b-cam")]);
        rejoin(&matrix, vec![first(id), second("b-cam")], &[id]);
        {
            let inner = matrix.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let layout = session.composition.as_ref().unwrap();
            assert!(!layout.is_down(), "{id}: opened, but the layout stays down");
            assert_eq!([&layout.primary_input_id, &session.active], [id, id]);
        }
        // The second camera's pad is stale after the fault: the next pass rebuilds it.
        rejoin(&matrix, vec![first(id), second("b-cam")], &["b-cam"]);
        assert_eq!(legs(&matrix), [id, "b-cam"]);
        let proven = matrix.engine.known_good.lock().confirmed_target().unwrap();
        let inner = matrix.engine.inner.lock();
        let stored = [
            ("running", inner.current_params.clone().unwrap()),
            ("asked for", inner.intent.intended.clone().unwrap()),
            ("rollback", proven.params),
        ]
        .map(|(settings, params)| (settings, params.input_id));
        let expected = ["running", "asked for", "rollback"];
        assert_eq!(
            stored,
            expected.map(|settings| (settings, Some(id.to_string())))
        );
    }
}

/// Every camera that is back has been so for long enough. The change this queues, if any.
fn settled(matrix: &Matrix) -> Option<(TransitionKind, StartParams)> {
    {
        let mut inner = matrix.engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        for back in ctx.committed_at.values_mut() {
            *back = back
                .checked_sub(Duration::from_millis(RESUME_STABLE_DWELL_MS))
                .unwrap();
        }
    }
    matrix.engine.composition_suspend_tick();
    let inner = matrix.engine.inner.lock();
    let request = inner.intent.pending.as_ref()?;
    Some((request.kind, request.projection.clone()))
}

fn assert_resumes(matrix: &Matrix, first: &str, second: &str) {
    let (kind, layout) = settled(matrix).expect("the layout resumes");
    assert_eq!(kind, TransitionKind::Resume);
    assert_eq!(layout.input_id.as_deref(), Some(first));
    assert_eq!(layout.composition.unwrap().secondary_input_id, second);
}

/// The stream shows the second camera alone by the time the first one is back, or is just
/// being rebuilt for that.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_camera_back_after_the_grace_resumes_its_layout() {
    for id in IDS {
        for during in [false, true] {
            let matrix = layout();
            matrix.registry(vec![second("b-cam")]);
            if during {
                let back = registry(vec![first(id), second("b-cam")]);
                *matrix.engine.device_registry.lock().unwrap() = back;
            }
            matrix.suspend_to_second().await;
            assert_eq!(legs(&matrix), ["b-cam"]);
            rejoin(&matrix, vec![first(id), second("b-cam")], &[id]);
            assert_eq!(legs(&matrix), [id, "b-cam"], "{id}: not opened again");
            assert_resumes(&matrix, id, "b-cam");
        }
    }
}

/// With both cameras gone the stream is on black. The first one back ends that, whichever it
/// is, and the layout waits for the other.
async fn both_lost(during: bool) {
    for (back, late) in [
        (first("a-cam"), second("b-cam")),
        (first("a-renumbered"), second("b-renumbered")),
        (second("b-cam"), first("a-renumbered")),
        (second("b-renumbered"), first("a-cam")),
    ] {
        let mut matrix = layout();
        matrix.registry(vec![]);
        if during {
            *matrix.engine.device_registry.lock().unwrap() = registry(vec![back.clone()]);
        }
        matrix.suspend_to_second().await;
        rejoin(&matrix, vec![back.clone()], &[&back.id]);
        assert_eq!(legs(&matrix), [back.id.as_str()], "not opened again");
        let first_is_back = back.serial.as_deref() == Some("FIRST");
        let gone = if first_is_back { "b-cam" } else { "a-cam" };
        matrix.checkpoint(CaptureState::Degraded, &back.id, &[gone]);
        assert!(settled(&matrix).is_none(), "one camera is still away");
        rejoin(&matrix, vec![back.clone(), late.clone()], &[&late.id]);
        let (first, second) = if first_is_back {
            (&back.id, &late.id)
        } else {
            (&late.id, &back.id)
        };
        assert_resumes(&matrix, first, second);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layout_that_lost_both_cameras_gets_them_back() {
    both_lost(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layout_whose_cameras_return_during_the_rebuild_gets_them_back() {
    both_lost(true).await;
}

/// The safe harbor after a failed resume knows no camera, and the first one is unplugged
/// again meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_camera_is_waited_for_after_a_failed_resume() {
    let matrix = layout();
    matrix.registry(vec![second("b-cam")]);
    matrix.suspend_to_second().await;
    rejoin(&matrix, vec![first("a-cam"), second("b-cam")], &["a-cam"]);
    assert_resumes(&matrix, "a-cam", "b-cam");
    let harbor = standby_only_projection(&request("a-cam"), None);
    let refused = EngineError::Internal("refused".into());
    matrix.internal_factory(Arc::new(Mutex::new(vec![Err(refused), Ok(harbor)])));
    let handle = tokio::runtime::Handle::current();
    matrix.engine.internal_transition_tick(&handle);
    matrix.await_transition().await;
    assert_eq!(
        matrix.engine.inner.lock().session.as_ref().unwrap().active,
        STANDBY_LEG_ID
    );
    matrix.registry(vec![second("b-cam")]);
    matrix.run_suspend().await;
    assert_eq!(legs(&matrix), ["b-cam"]);
    rejoin(
        &matrix,
        vec![first("a-renumbered"), second("b-cam")],
        &["a-renumbered"],
    );
    assert_resumes(&matrix, "a-renumbered", "b-cam");
}

/// Two cameras of one model can report the same serial. The one on air is never taken for
/// the one that is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_twin_of_the_lost_first_camera_stays_on_air() {
    let twin = DiscoveredDevice {
        id: "b-cam".into(),
        path: Some("b-cam".into()),
        ..first("a-cam")
    };
    let mut matrix = Matrix::streaming(vec![first("a-cam"), twin.clone()], "a-cam");
    matrix.composition();
    matrix.registry(vec![twin.clone()]);
    matrix.suspend_to_second().await;
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
    rejoin(&matrix, vec![first("a-cam"), twin], &["a-cam"]);
    assert_resumes(&matrix, "a-cam", "b-cam");
}

/// The first and the second camera of the layout asked for, and of the live one if there is
/// one.
fn named(matrix: &Matrix) -> Vec<[String; 2]> {
    let inner = matrix.engine.inner.lock();
    let asked = inner.intent.intended.clone().unwrap();
    let second = asked.composition.unwrap().secondary_input_id;
    let mut layouts = vec![[asked.input_id.unwrap(), second]];
    if let Some(live) = &inner.session.as_ref().unwrap().composition {
        layouts.push([
            live.primary_input_id.clone(),
            live.secondary_input_id.clone(),
        ]);
    }
    layouts
}

/// The first camera is away, and the second one is plugged into another port and gets its
/// number. It is still the second one, and no layout names one number twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_camera_on_the_first_ones_number_stays_the_second() {
    for late in ["b-cam", "c-cam"] {
        let mut matrix = layout();
        matrix.registry(vec![second("b-cam")]);
        matrix.suspend_to_second().await;
        // Its old leg has to let go first, which can take more than one pass.
        traded_numbers::open_until(&matrix, &[second("a-cam")], &["a-cam"]);
        assert_eq!(
            named(&matrix),
            [["serial:FIRST".into(), "a-cam".to_string()]]
        );
        matrix.checkpoint(CaptureState::Degraded, "a-cam", &["serial:FIRST"]);
        assert!(settled(&matrix).is_none(), "the first camera is still away");
        rejoin(&matrix, vec![second("a-cam"), first(late)], &[late]);
        assert_resumes(&matrix, late, "a-cam");
    }
}

/// A third camera that gets the lost first one's number takes its place, also with the
/// second one gone. The first one is back under another number then, and stays off air.
#[tokio::test(flavor = "multi_thread")]
async fn a_third_camera_on_the_first_ones_number_takes_its_place() {
    let third = || DiscoveredDevice {
        serial: Some("THIRD".into()),
        ..camera("a-cam", "image/jpeg")
    };
    for left in [vec![second("b-cam")], vec![]] {
        for during in [false, true] {
            let case = format!("left={}, during={during}", left.len());
            let matrix = layout();
            matrix.registry(left.clone());
            let plugged = [vec![third()], left.clone()].concat();
            if during {
                *matrix.engine.device_registry.lock().unwrap() = registry(plugged.clone());
            }
            matrix.suspend_to_second().await;
            rejoin(&matrix, plugged, &["a-cam"]);
            rejoin(
                &matrix,
                vec![third(), second("b-cam"), first("c-cam")],
                &["b-cam"],
            );
            assert_eq!(legs(&matrix), ["a-cam", "b-cam"], "{case}");
            let on_air = {
                let inner = matrix.engine.inner.lock();
                inner.session.as_ref().unwrap().cameras.identity("a-cam")
            };
            assert_eq!(on_air.as_deref(), Some("serial:THIRD"), "{case}");
            assert_resumes(&matrix, "a-cam", "b-cam");
        }
    }
}

/// Both cameras are lost and come back with their numbers traded, as after a hub was
/// unplugged: one by one or together, in the live layout or while the stream is rebuilt.
#[tokio::test(flavor = "multi_thread")]
async fn cameras_that_trade_numbers_keep_their_places() {
    let traded = || [first("b-cam"), second("a-cam")];
    let one_by_one = [vec![0], vec![1], vec![0, 1]];
    for before in one_by_one {
        let back: Vec<_> = before.iter().map(|at| traded()[*at].clone()).collect();
        let live = layout();
        live.registry(vec![]);
        let ids: Vec<_> = back.iter().map(|row| row.id.as_str()).collect();
        rejoin(&live, back.clone(), &ids);
        let next = if before == [0] { "a-cam" } else { "b-cam" };
        rejoin(&live, traded().to_vec(), &[next]);
        rejoin(&live, traded().to_vec(), &["a-cam", "b-cam"]);
        let expected = ["b-cam".to_string(), "a-cam".to_string()];
        assert_eq!(named(&live), [expected.clone(), expected], "{before:?}");
        let up = |matrix: &Matrix| {
            let inner = matrix.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            !session.composition.as_ref().unwrap().is_down()
        };
        assert!(up(&live), "{before:?}: the layout stays down");
        assert_eq!(legs(&live), ["a-cam", "b-cam"], "{before:?}");
        drop(live);

        let rebuilt = layout();
        rebuilt.registry(vec![]);
        *rebuilt.engine.device_registry.lock().unwrap() = registry(back);
        rebuilt.suspend_to_second().await;
        rejoin(&rebuilt, traded().to_vec(), &["a-cam", "b-cam"]);
        assert_eq!(legs(&rebuilt), ["a-cam", "b-cam"], "{before:?}");
        assert_resumes(&rebuilt, "b-cam", "a-cam");
    }
}

/// Settings to go back to that show other cameras are none of a returned camera's business.
#[test]
fn a_layout_of_other_cameras_is_left_alone() {
    let matrix = layout();
    let mut other = matrix.engine.inner.lock().current_params.clone().unwrap();
    other.input_id = Some("c-cam".into());
    other.composition.as_mut().unwrap().secondary_input_id = "d-cam".into();
    matrix.engine.force_known_good(other.clone());
    matrix.registry(vec![]);
    rejoin(
        &matrix,
        vec![first("a-renumbered"), second("b-renumbered")],
        &["a-renumbered", "b-renumbered"],
    );
    let moved = ["a-renumbered".to_string(), "b-renumbered".to_string()];
    assert_eq!(named(&matrix), [moved.clone(), moved]);
    let kept = matrix.engine.known_good.lock().confirmed_target().unwrap();
    assert_eq!(kept.params, other);
}

fn retire_layout(matrix: &Matrix, present: Vec<DiscoveredDevice>) -> StartParams {
    let engine = &matrix.engine;
    *engine.device_registry.lock().unwrap() = registry(present);
    let (mut replaced, params) = {
        let mut inner = engine.inner.lock();
        let rebuild = Rebuild::replacing(&inner);
        inner.rebuild = rebuild;
        let session = inner.session.take().unwrap();
        inner.rebuild.restoring = true;
        inner.change_in_flight = true;
        (session, inner.current_params.clone().unwrap())
    };
    let _ = replaced.pipeline.set_state(gst::State::Null);
    replaced.teardown();
    params
}

/// A settings change fails because the first camera is gone, and its rollback stands in with
/// the second one. A rebuild opens again what the engine had open through libuvc, but this
/// camera has its kernel driver: only the layout knows of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_waits_for_the_first_camera_of_its_layout() {
    let matrix = layout();
    let engine = &matrix.engine;
    let mut params = retire_layout(&matrix, vec![second("b-cam")]);
    let built = engine.build_or_replace(&mut params, |params| {
        if params.composition.is_some() {
            return Err(EngineError::CaptureUnavailable {
                message: "the first camera is gone".into(),
                capture_causes: Vec::new(),
            });
        }
        engine.build_session_with_origin(params, AudioBackend::Alsa, StartOrigin::Internal)
    });
    let session = built.expect("the second camera stands in");
    session.pipeline.set_state(gst::State::Playing).unwrap();
    {
        let mut inner = engine.inner.lock();
        inner.session = Some(session);
        inner.rebuild = Rebuild::default();
        inner.change_in_flight = false;
    }
    assert_eq!(legs(&matrix), ["b-cam"]);
    rejoin(
        &matrix,
        vec![first("a-renumbered"), second("b-cam")],
        &["a-renumbered"],
    );
    assert_eq!(legs(&matrix), ["a-renumbered", "b-cam"], "not opened again");
    let moved = ["a-renumbered".to_string(), "b-cam".to_string()];
    assert_eq!(named(&matrix), [moved]);
}

fn rebuild_without_secondary(matrix: &Matrix, present: Vec<DiscoveredDevice>, expected: &str) {
    use crate::engine::{composition::validate_request_with, platform_plan::PlatformPlan};

    let engine = &matrix.engine;
    let mut params = retire_layout(matrix, present);
    let mut session = engine
        .build_or_replace(&mut params, |params| {
            if let Some(layout) = &params.composition {
                // The host has no hardware compositor. Run its camera validation.
                validate_request_with(
                    PlatformPlan::new(HardwareKind::Rk3588),
                    params.input_id.as_deref(),
                    layout,
                    &engine.build_cameras(),
                    true,
                )?;
                panic!("the second camera is unplugged");
            }
            engine.build_session_with_origin(params, AudioBackend::Alsa, StartOrigin::Internal)
        })
        .expect("the available camera can stream alone");
    assert_eq!(session.active, expected, "before any recovery tick");
    session.pipeline.set_state(gst::State::Playing).unwrap();
    {
        let mut inner = engine.inner.lock();
        inner.join_cameras(&mut session, &params);
        inner.session = Some(session);
        inner.current_params = Some(params);
        inner.settle_deviation(Some(TransitionKind::Suspend), 0);
        inner.rebuild = Rebuild::default();
        inner.change_in_flight = false;
    }
}

// Discovery does not prove a picture. Supervision keeps checking the same
// registry after a silent open. Only age the dwell once the new ID commits.
fn assert_inset_returns(matrix: &Matrix) {
    use crate::engine::capture_resilience::REBIND_ATTEMPT_BUDGET;
    use cerastream_ipc::error::CaptureCause;

    for attempt in 1..=REBIND_ATTEMPT_BUDGET {
        {
            let inner = matrix.engine.inner.lock();
            let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
            if ctx.committed_at.contains_key("b-renumbered") {
                break;
            }
            assert_eq!(
                ctx.capture_causes.get("b-cam"),
                Some(&CaptureCause::NoSignal)
            );
            assert_eq!(ctx.lanes["b-cam"].fast_attempts, attempt);
            assert!(
                attempt < REBIND_ATTEMPT_BUDGET,
                "inset never sent a picture"
            );
        }
        matrix.assert_capture(CaptureState::Degraded, "a-cam", &["b-cam"]);
        matrix.engine.composition_suspend_tick();
        assert!(matrix.engine.inner.lock().intent.pending.is_none());
        matrix.engine.capture_rebind_tick();
    }
    assert_resumes(matrix, "a-cam", "b-renumbered");
}

fn rollback_without_secondary(mut present: Vec<DiscoveredDevice>, silent_first: bool) {
    let mut matrix = layout();
    present.push(first("a-cam"));
    rebuild_without_secondary(&matrix, present.clone(), "a-cam");
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
    assert!(settled(&matrix).is_none(), "the inset is still missing");
    present.push(second("b-renumbered"));
    if silent_first {
        let realize = matrix.engine.test_leg_realizer.lock().clone().unwrap();
        let playable = Arc::clone(&realize);
        matrix
            .engine
            .set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
                let leg = realize(pipeline, switch, id, index)?.unwrap();
                assert_eq!(id, "b-renumbered");
                leg.sink_pad
                    .peer()
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop)
                    .unwrap();
                Ok(Some(leg))
            }));
        matrix.registry(present);
        matrix.engine.set_test_leg_realizer(playable);
        matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
    } else {
        matrix.registry(present);
    }
    assert_inset_returns(&matrix);
}

#[test]
fn rollback_without_secondary_keeps_the_primary_instead_of_black() {
    rollback_without_secondary(vec![], false);
}

#[test]
fn rollback_recovers_the_inset_after_a_silent_first_open_without_another_plug() {
    rollback_without_secondary(vec![], true);
}

#[test]
fn rollback_without_secondary_keeps_the_primary_instead_of_a_third_camera() {
    rollback_without_secondary(vec![camera("0-third", "image/jpeg")], false);
}

#[test]
fn the_inset_returns_after_the_main_camera_drops_later_than_rollback() {
    let mut matrix = layout();
    let third = camera("0-third", "image/jpeg");
    rebuild_without_secondary(&matrix, vec![third.clone(), first("a-cam")], "a-cam");
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);

    matrix.registry(vec![third.clone()]);
    matrix.checkpoint(CaptureState::Degraded, "0-third", &["a-cam", "b-cam"]);
    let (start, clock) = matrix.clock();
    rejoin(
        &matrix,
        vec![third, second("b-renumbered")],
        &["b-renumbered"],
    );
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS - 1);
    matrix.checkpoint(CaptureState::Degraded, "0-third", &["a-cam"]);
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS);
    matrix.checkpoint(CaptureState::Degraded, "b-renumbered", &["a-cam"]);
    assert!(settled(&matrix).is_none());
}

/// The main camera is back first. The third one gives way to it, and the layout still waits for the inset.
#[test]
fn the_main_camera_returns_before_the_inset_after_a_later_loss() {
    let mut matrix = layout();
    let spare = camera("0-third", "image/jpeg");
    rebuild_without_secondary(&matrix, vec![spare.clone(), first("a-cam")], "a-cam");
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
    matrix.registry(vec![spare.clone()]);
    let (start, clock) = matrix.clock();
    rejoin(&matrix, vec![spare.clone(), first("a-cam")], &["a-cam"]);
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS - 1);
    matrix.checkpoint(CaptureState::Degraded, "0-third", &["b-cam"]);
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS);
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
    assert!(settled(&matrix).is_none(), "the inset is still away");
    rejoin(
        &matrix,
        vec![spare, first("a-cam"), second("b-cam")],
        &["b-cam"],
    );
    assert_resumes(&matrix, "a-cam", "b-cam");
}

#[test]
fn a_secondary_error_during_rollback_allows_one_handoff_to_the_primary() {
    let matrix = layout();
    let engine = &matrix.engine;
    let (params, source) = {
        let mut inner = engine.inner.lock();
        inner.rebuild = Rebuild::replacing(&inner);
        inner.rebuild.restoring = true;
        let session = inner.session.as_ref().unwrap();
        let inset = session.legs.iter().find(|leg| leg.id == "b-cam").unwrap();
        (
            inner.current_params.clone().unwrap(),
            inset.elements[0].clone(),
        )
    };
    gst::element_error!(source, gst::ResourceError::OpenRead, ("inset unplugged"));
    let error = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .rollback_camera_error()
        .expect("the second camera ended the layout");
    let replacement = engine.stand_in_for_rollback(&params, Some(&error)).unwrap();
    assert_eq!(replacement.input_id.as_deref(), Some("a-cam"));
    assert!(replacement.composition.is_none());
    assert!(engine
        .stand_in_for_rollback(&params, Some(&error))
        .is_none());
}

/// The second camera is gone, and then the main one that was opened alone. The layout gets one more stream, which
/// waits for both. That is the last one.
#[test]
fn a_primary_error_after_the_handoff_allows_a_last_one_to_the_secondary() {
    use crate::engine::held_devices::camera_unavailable;
    use cerastream_ipc::error::CaptureCause;

    let matrix = layout();
    let engine = &matrix.engine;
    let params = engine.known_good_confirmed().unwrap();
    engine.inner.lock().rebuild.restoring = true;
    let after_loss_of = |id| {
        let error = camera_unavailable(id, CaptureCause::NoSignal, "stopped sending video");
        let next = engine.stand_in_for_rollback(&params, Some(&error))?;
        assert!(next.composition.is_none());
        next.input_id
    };
    assert_eq!(after_loss_of("b-cam").as_deref(), Some("a-cam"));
    assert_eq!(after_loss_of("a-cam").as_deref(), Some("b-cam"));
    let first = engine.inner.lock().rebuild.layout_primary.clone();
    assert_eq!(first.as_deref(), Some("a-cam"));
    for id in ["a-cam", "b-cam"] {
        assert_eq!(after_loss_of(id), None);
    }
}

/// The second camera drops as the undo opens the layout, and the main one as it is then opened alone. The undo
/// goes on with a third stream, where the second camera is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_goes_on_after_the_cameras_of_its_layout_fail_in_turn() {
    use crate::engine::composition::READY_TRIAL_SPEC;
    use crate::engine::start_attempt::LegacyStream;
    use cerastream_core::graph::spec::ElementSpec;
    use cerastream_ipc::messages::ConfigChangePhase::Reverted;

    let matrix = layout();
    let running = {
        let mut inner = matrix.engine.inner.lock();
        // The matrix never ran a Start, and an Apply is refused without the stream of one.
        inner.legacy_stream = Some(LegacyStream::new().unwrap());
        inner.current_params.clone().unwrap()
    };
    // This host has no compositor, and a change that keeps the layout is refused without one.
    let own = Arc::as_ptr(&matrix.engine) as usize;
    READY_TRIAL_SPEC
        .lock()
        .push((own, ElementSpec::new("identity")));
    let owner = Arc::downgrade(&matrix.engine);
    let left = Mutex::new(vec![
        ("b-cam", None),
        ("a-cam", Some("a-cam")),
        ("a-cam", Some("b-cam")),
        ("", None),
    ]);
    matrix.engine.set_test_session_factory(Arc::new(move || {
        let (on_air, lost) = left.lock().unwrap().pop().expect("four graphs at most");
        if on_air.is_empty() {
            return Err(EngineError::Internal("refused".into()));
        }
        let engine = owner.upgrade().unwrap();
        let alone = StartParams {
            input_id: Some(on_air.into()),
            composition: None,
            ..running.clone()
        };
        let mut session =
            engine.build_session_with_origin(&alone, AudioBackend::Alsa, StartOrigin::Internal)?;
        session.transport = Arc::new(MatrixTransport {
            links_up: true,
            stop_delay: Duration::ZERO,
        });
        if lost == Some("b-cam") {
            session.composition = Some(CompositionSession::new(
                session.switch.clone().unwrap(),
                "a-cam".into(),
                running.composition.clone().unwrap(),
            ));
        }
        if let Some(lost) = lost {
            let mut state = session.picture.graph.state.lock();
            state.failed_camera = Some(lost.into());
            state.ended = true;
        }
        Ok(session)
    }));
    let change = serde_json::from_value(serde_json::json!({"framerate":25})).unwrap();
    let result = matrix.engine.change_config(change).await;
    READY_TRIAL_SPEC.lock().retain(|(engine, _)| *engine != own);
    let result = result.unwrap();
    assert_eq!(result.phase, Reverted, "{result:?}");
    matrix.assert_capture(CaptureState::Degraded, "b-cam", &["a-cam"]);
    let inner = matrix.engine.inner.lock();
    let running = inner.current_params.as_ref().unwrap();
    assert_eq!(running.input_id.as_deref(), Some("b-cam"));
    assert!(running.composition.is_none());
}

#[test]
fn a_layout_rollback_never_treats_a_reported_primary_loss_as_inset_only() {
    use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry};

    let matrix = layout();
    let engine = &matrix.engine;
    let params = engine.known_good_confirmed().unwrap();
    engine.inner.lock().rebuild.restoring = true;
    // The opens failed before discovery removed either camera.
    let error = EngineError::CaptureUnavailable {
        message: "both cameras unplugged".into(),
        capture_causes: ["b-cam", "a-cam"]
            .map(|id| CaptureCauseEntry {
                device: id.into(),
                cause: CaptureCause::NoSignal,
            })
            .into(),
    };
    let replacement = engine.stand_in_for_rollback(&params, Some(&error)).unwrap();
    assert_eq!(replacement.input_id.as_deref(), Some("b-cam"));
}

#[test]
fn rollback_without_either_layout_camera_returns_to_the_secondary() {
    let mut matrix = layout();
    let third = camera("0-third", "image/jpeg");
    rebuild_without_secondary(&matrix, vec![third.clone()], "0-third");
    matrix.checkpoint(CaptureState::Degraded, "0-third", &["a-cam", "b-cam"]);

    let (start, clock) = matrix.clock();
    rejoin(&matrix, vec![third, second("b-cam")], &["b-cam"]);
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS - 1);
    matrix.checkpoint(CaptureState::Degraded, "0-third", &["a-cam"]);
    matrix.tick_at(start, &clock, RESUME_STABLE_DWELL_MS);
    matrix.checkpoint(CaptureState::Degraded, "b-cam", &["a-cam"]);
}

#[test]
fn rollback_without_secondary_keeps_the_automatically_selected_primary() {
    let mut matrix = layout();
    {
        let mut inner = matrix.engine.inner.lock();
        let mut automatic = inner.current_params.clone().unwrap();
        automatic.input_id = None;
        inner.current_params = Some(automatic.clone());
        inner.intent.intended = Some(automatic.clone());
        drop(inner);
        matrix.engine.force_known_good(automatic);
    }
    let present = vec![camera("0-third", "image/jpeg"), first("a-cam")];
    rebuild_without_secondary(&matrix, present, "a-cam");
    matrix.checkpoint(CaptureState::Degraded, "a-cam", &["b-cam"]);
}

/// Rollback left the main camera alone on air. One change is applied there and the next one undone, and the
/// layout still returns with its second camera.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rolled_back_layout_returns_after_changes_on_the_main_camera_alone() {
    use crate::engine::start_attempt::LegacyStream;
    use cerastream_ipc::messages::ConfigChangePhase::{Applied, Reverted};

    let matrix = layout();
    rebuild_without_secondary(&matrix, vec![first("a-cam")], "a-cam");
    let running = {
        let mut inner = matrix.engine.inner.lock();
        // The matrix never ran a Start, and an Apply is refused without the stream of one.
        inner.legacy_stream = Some(LegacyStream::new().unwrap());
        inner.current_params.clone().unwrap()
    };
    let encoder = StartParams {
        pipeline: "v4l_mjpeg".into(),
        ..running
    };
    let refused = || EngineError::Internal("refused".into());
    for (delta, builds, phase) in [
        (
            serde_json::json!({"pipeline":"v4l_mjpeg"}),
            vec![Ok(encoder.clone())],
            Applied,
        ),
        (
            serde_json::json!({"framerate":25}),
            vec![Err(refused()), Ok(encoder)],
            Reverted,
        ),
    ] {
        matrix.internal_factory(Arc::new(Mutex::new(builds)));
        let change = serde_json::from_value(delta).unwrap();
        let result = matrix.engine.change_config(change).await.unwrap();
        assert_eq!(result.phase, phase, "{result:?}");
        matrix.assert_capture(CaptureState::Degraded, "a-cam", &["b-cam"]);
        assert!(settled(&matrix).is_none(), "the inset is still missing");
    }
    matrix.registry(vec![first("a-cam"), second("b-renumbered")]);
    assert_inset_returns(&matrix);
}

#[path = "traded_numbers.rs"]
mod traded_numbers;

/// The camera was already missing from discovery when Apply took its snapshot.
/// Use the actual layout selection error, before either leg can be probed.
fn rollback_with_only(survivor: DiscoveredDevice, missing: DiscoveredDevice) {
    use crate::engine::composition::validate_request_with;
    use crate::engine::platform_plan::PlatformPlan;

    let mut matrix = layout();
    let engine = &matrix.engine;
    let mut params = retire_layout(&matrix, vec![survivor.clone()]);
    let mut session = engine
        .build_or_replace(&mut params, |params| {
            if let Some(layout) = &params.composition {
                validate_request_with(
                    PlatformPlan::new(HardwareKind::Rk3588),
                    params.input_id.as_deref(),
                    layout,
                    &engine.build_cameras(),
                    true,
                )?;
                panic!("both cameras would be required");
            }
            engine.build_session_with_origin(params, AudioBackend::Alsa, StartOrigin::Internal)
        })
        .expect("the working camera can carry the program");
    assert_eq!(session.active, survivor.id);
    session.transport = Arc::new(MatrixTransport {
        links_up: true,
        stop_delay: Duration::ZERO,
    });
    let selected = session.arm_picture(false).unwrap();
    crate::engine::play_state::request(session.pipeline.upcast_ref(), selected, None).unwrap();
    {
        let mut inner = engine.inner.lock();
        inner.join_cameras(&mut session, &params);
        inner.session = Some(session);
        inner.current_params = Some(params);
        inner.settle_deviation(Some(TransitionKind::Suspend), 0);
        inner.rebuild = Rebuild::default();
        inner.change_in_flight = false;
    }
    matrix.checkpoint(CaptureState::Degraded, &survivor.id, &[&missing.id]);
    assert!(settled(&matrix).is_none());
    let id = missing.id.clone();
    rejoin(&matrix, vec![survivor, missing], &[&id]);
    assert_resumes(&matrix, "a-cam", "b-cam");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_the_inset_when_discovery_lost_the_main_camera() {
    rollback_with_only(second("b-cam"), first("a-cam"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_the_main_camera_when_discovery_lost_the_inset() {
    rollback_with_only(first("a-cam"), second("b-cam"));
}

/// Both cameras of a layout report one serial and are on a hub, which is plugged in at another
/// port. They are listed one after the other, each under its own number. The main camera is
/// still the main one, and the inset is still the inset.
#[tokio::test(flavor = "multi_thread")]
async fn two_cameras_with_one_serial_keep_their_places_when_their_hub_moves() {
    let on = |id: &str, hub: &str| {
        let port = if id == "a-cam" { 1 } else { 2 };
        DiscoveredDevice {
            physical_group_id: Some(format!("usb:{hub}.{port}")),
            ..first(id)
        }
    };
    for order in [["b-cam", "a-cam"], ["a-cam", "b-cam"]] {
        let cameras = vec![on("a-cam", "5-1"), on("b-cam", "5-1")];
        let mut matrix = Matrix::streaming(cameras, "a-cam");
        matrix.composition();
        matrix.registry(vec![]);
        matrix.suspend_to_second().await;
        let moved = order.map(|id| on(id, "6-1"));
        rejoin(&matrix, vec![moved[0].clone()], &[order[0]]);
        rejoin(&matrix, moved.to_vec(), &[order[1]]);
        let (_, resumed) = settled(&matrix).expect("the layout resumes");
        let layout = resumed.composition.unwrap();
        let shown = [resumed.input_id.unwrap(), layout.secondary_input_id];
        let inner = matrix.engine.inner.lock();
        let cameras = &inner.session.as_ref().unwrap().cameras;
        let camera = |id: &str| cameras.place(id).unwrap().camera().unwrap();
        let ports = shown.map(|id| camera(&id).physical_group_id.clone().unwrap());
        assert_eq!(ports, ["usb:6-1.1", "usb:6-1.2"], "{order:?}");
    }
}
