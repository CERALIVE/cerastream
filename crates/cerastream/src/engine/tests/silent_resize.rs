//! A USB camera now and then opens without ever sending a picture, and the next open works.
//! A live size change opens the camera it puts on air once more before the old size returns.

use super::*;
use crate::engine::capture::{capture_leg_spec, CaptureLegBuild};
use crate::engine::capture_rebind::{REJOIN_SPEC, START_PROBE_TIMEOUT};
use crate::engine::composition::CompositionSelection;
use crate::engine::encode::leg_output_caps;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::{
    ChangeConfigResult, ConfigChangePhase, StopParams, StopResult, TargetedStopOutcome,
};

type Answer = tokio::sync::oneshot::Receiver<Result<StopResult, EngineError>>;

/// The Start opens A for its check, then for the stream. The change's check comes next.
const CHECK: usize = 2;

async fn streaming(fixture: &Fixture) -> Arc<Engine> {
    let engine = engine_with(fixture, vec![bench(fixture.root())]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    assert_eq!(opened_ports().len(), CHECK);
    Arc::new(engine)
}

/// `count` opens of A from `open` on send no picture. `then` runs once the last is set up.
fn silent(open: usize, count: usize, then: impl FnOnce() + Send + 'static) {
    on_close(open - 1, move || {
        BUS.lock().as_mut().unwrap().silence_next_decoder = true;
        if count > 1 {
            silent(open + 1, count - 1, then);
        } else {
            then();
        }
    });
}

async fn change(engine: &Engine, delta: serde_json::Value) -> ChangeConfigResult {
    let change = engine.change_config(serde_json::from_value(delta).unwrap());
    change.await.expect("the Apply runs")
}

fn size() -> serde_json::Value {
    serde_json::json!({"resolution": "1920x1080"})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_size_change_is_tried_once_more() {
    if !in_own_process(module_path!(), "a_silent_size_change_is_tried_once_more") {
        return;
    }
    for (silences, phase, opens, on_air) in [
        // The second check has a picture, and the stream opens A.
        (1, ConfigChangePhase::Applied, 3, A),
        // Then the rollback checks A at the old size, and the stream opens it.
        (2, ConfigChangePhase::Reverted, 4, A),
        // The rollback gets no second try. It stands by, as before.
        (3, ConfigChangePhase::Reverted, 3, STANDBY_LEG_ID),
    ] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture).await;
        silent(CHECK, silences, || ());
        let result = change(&engine, size()).await;
        assert_eq!(
            (result.phase, result.state, opened_ports().len() - CHECK),
            (phase, StreamState::Streaming, opens),
            "{silences} silent: {result:?}"
        );
        assert_eq!(active_input(&engine).as_deref(), Some(on_air), "{silences}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A layout checks its main camera on a path of its own. The compositor exists only on the
/// device, so this builds the camera inputs without streaming them.
#[test]
fn a_silent_main_camera_of_a_layout_is_tried_once_more() {
    let name = "a_silent_main_camera_of_a_layout_is_tried_once_more";
    if !in_own_process(module_path!(), name) {
        return;
    }
    // Two checks of A, then the second camera's, whose chain opens A here too. The rollback
    // gets no second try either.
    for (restoring, plays, opens) in [(false, true, 3), (true, false, 1)] {
        let fixture = Fixture::new();
        let (primary, secondary) = (bench(fixture.root()), h265_camera());
        let engine = engine_with(&fixture, vec![primary.clone(), secondary.clone()]);
        {
            let mut inner = engine.inner.lock();
            inner.change_in_flight = true;
            inner.rebuild.resized = true;
            inner.rebuild.restoring = restoring;
        }
        BUS.lock().as_mut().unwrap().silence_next_decoder = true;
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let resolved = resolve_session_encode(HardwareKind::Generic, &params).unwrap();
        let layout = serde_json::json!({"secondary_input_id": C, "layout": "pip-top-right"});
        let layout = serde_json::from_value(layout).unwrap();
        let pipeline = gst::Pipeline::new();
        let compositor = gst::ElementFactory::make("compositor").build().unwrap();
        pipeline.add(&compositor).unwrap();
        // The layout's own chain needs the device's memory. This one opens A on the host.
        let chain = CaptureLegBuild {
            out_caps: &leg_output_caps(resolved.output, HardwareKind::Generic),
            intent: resolved.intent,
            selected: Some(A),
            overrides: &resolved.requested,
            plan: PlatformPlan::new(HardwareKind::Generic),
            video: resolved.video,
            input_mode: None,
        };
        let chain = capture_leg_spec(&chain, &primary).ok().unwrap();
        REJOIN_SPEC.lock().push((pipeline.clone(), chain));
        let cameras = CompositionSelection { primary, secondary };
        let inputs = engine
            .build_composition_inputs(&pipeline, compositor, &layout, cameras, &resolved, None);
        assert_eq!(
            (inputs.is_ok(), opened_ports().len()),
            (plays, opens),
            "restoring {restoring}: {:?}",
            inputs.err()
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_other_refused_change_is_tried_again() {
    if !in_own_process(module_path!(), "no_other_refused_change_is_tried_again") {
        return;
    }
    let quiet = |bus: &mut Bus| bus.silence_next_decoder = true;
    let ends = |bus: &mut Bus| bus.end_next_decoder = true;
    let busy = |bus: &mut Bus| bus.fault = Some(replug_start::Fault::Busy);
    let bad = |bus: &mut Bus| bus.fault = Some(replug_start::Fault::Persistent);
    let rate = || serde_json::json!({"framerate": 30});
    type Refusal = fn(&mut Bus);
    // One check of the new settings, then what the rollback opens.
    let cases: [(&str, serde_json::Value, Refusal, usize); 4] = [
        ("no picture at a new rate", rate(), quiet, 1 + 2),
        ("ended before the limit", size(), ends, 1 + 2),
        ("busy", size(), busy, 1 + 1),
        ("failed negotiation", size(), bad, 1 + 1),
    ];
    for (case, delta, refuse, opens) in cases {
        let fixture = Fixture::new();
        let engine = streaming(&fixture).await;
        on_close(CHECK - 1, move || refuse(BUS.lock().as_mut().unwrap()));
        let result = change(&engine, delta).await;
        assert_eq!(
            (result.phase, result.state, opened_ports().len() - CHECK),
            (ConfigChangePhase::Reverted, StreamState::Streaming, opens),
            "{case}: {result:?}"
        );
        engine.stop(None).await.expect("the stream stops");
    }
}

/// When a silent check opened A, and when it let go of it.
struct Check {
    opened: Instant,
    closed: Instant,
}

impl Check {
    /// Left alone, a silent check takes its whole window, which opens just before the camera.
    fn cut_short(&self) -> bool {
        self.closed < self.opened + START_PROBE_TIMEOUT / 2
    }
}

/// Changes the size with A silent, and runs `cut` when check `nth` of the new size has
/// opened A. Returns that check with the change's result.
async fn cut_into(
    engine: &Arc<Engine>,
    nth: usize,
    cut: impl FnOnce() + Send + 'static,
) -> (Check, ChangeConfigResult) {
    let open = CHECK + nth - 1;
    let (sent, times) = std::sync::mpsc::channel();
    silent(CHECK, nth, move || {
        let closed = sent.clone();
        BUS.lock().as_mut().unwrap().on_open = Some(Box::new(move || {
            sent.send(Instant::now()).unwrap();
            cut();
        }));
        on_close(open, move || closed.send(Instant::now()).unwrap());
    });
    let result = change(engine, size()).await;
    let check = Check {
        opened: times.try_recv().expect("the check opened A"),
        closed: times.try_recv().expect("the check closed A"),
    };
    (check, result)
}

/// Stop's answer, driving the clean-up it waits for as the run loop would.
async fn answer(engine: &Engine, stop: Answer) -> StopResult {
    tokio::pin!(stop);
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let answered = async {
        loop {
            tokio::select! {
                stop = &mut stop => return stop.unwrap().expect("Stop succeeds"),
                _ = tick.tick() => engine.session_retirement_tick(),
            }
        }
    };
    let answered = tokio::time::timeout(Duration::from_secs(10), answered).await;
    answered.expect("Stop answers")
}

/// Any Stop ends the second try at once, and prevents it during the first. One that names
/// its stream cuts into the change. The other waits for the change to end, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_the_second_try() {
    if !in_own_process(module_path!(), "stop_cancels_the_second_try") {
        return;
    }
    for (named, nth) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture).await;
        let stream = engine.inner.lock().current_stream().unwrap().0;
        let params = named.then(|| StopParams {
            attempt_id: Some(stream),
            cause: Some(StopCause::Operator),
            ..StopParams::default()
        });
        let (stopped, stop) = tokio::sync::oneshot::channel();
        let (runtime, stopping) = (tokio::runtime::Handle::current(), Arc::clone(&engine));
        let (check, result) = cut_into(&engine, nth, move || {
            runtime.spawn(async move { stopped.send(stopping.stop(params).await) });
        })
        .await;
        let stop = answer(&engine, stop).await;
        let released = named.then_some(TargetedStopOutcome::Released);
        assert_eq!((stop.state, stop.outcome), (StreamState::Idle, released));
        let (reason, rollback) = if named {
            ("stopped", 0)
        } else {
            ("no_camera", 2)
        };
        assert_eq!(
            (result.reason.as_deref(), opened_ports().len() - CHECK),
            (Some(reason), nth + rollback),
            "named {named}: {result:?}"
        );
        if nth == 2 {
            assert!(check.cut_short());
        }
    }
}

/// So does unplugging the camera. The stream stands by for it, as after any loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplug_cancels_the_second_try() {
    if !in_own_process(module_path!(), "an_unplug_cancels_the_second_try") {
        return;
    }
    for nth in [1, 2] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture).await;
        let (check, result) = cut_into(&engine, nth, unplug_a).await;
        assert_eq!(
            (result.phase, result.state, opened_ports().len() - CHECK),
            (ConfigChangePhase::Reverted, StreamState::Streaming, nth),
            "{result:?}"
        );
        assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
        assert_eq!(waiting(&engine).0, [A]);
        if nth == 2 {
            assert!(check.cut_short());
        }
        engine.stop(None).await.expect("the stream stops");
    }
}
