//! A USB camera now and then opens without ever sending a picture, and the next open works.
//! A live change of size or rate opens the camera it puts on air once more before the old
//! one returns.

use super::unplug_during_change::program_engine;
use super::*;
use crate::engine::capture::{capture_leg_spec, CaptureLegBuild};
use crate::engine::capture_rebind::{REJOIN_SPEC, START_PROBE_TIMEOUT};
use crate::engine::composition::CompositionSelection;
use crate::engine::config_change_tests::kept_link::Receiver;
use crate::engine::encode::leg_output_caps;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::{
    ChangeConfigResult, ConfigChangePhase, StopParams, StopResult, TargetedStopOutcome,
};

type Answer = tokio::sync::oneshot::Receiver<Result<StopResult, EngineError>>;

/// What a change takes besides its silent checks, with room for a slow machine.
const BESIDES: Duration = Duration::from_secs(6);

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

fn rate() -> serde_json::Value {
    serde_json::json!({"framerate": 25})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_size_change_is_tried_once_more() {
    if in_own_process(module_path!(), "a_silent_size_change_is_tried_once_more") {
        tried_once_more(size()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_rate_change_is_tried_once_more() {
    if in_own_process(module_path!(), "a_silent_rate_change_is_tried_once_more") {
        tried_once_more(rate()).await;
    }
}

async fn tried_once_more(delta: serde_json::Value) {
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
        let result = change(&engine, delta.clone()).await;
        assert_eq!(
            (result.phase, result.state, opened_ports().len() - CHECK),
            (phase, StreamState::Streaming, opens),
            "{silences} silent: {result:?}"
        );
        assert_eq!(active_input(&engine).as_deref(), Some(on_air), "{silences}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Viewers keep one connection, packet count and clock. With no picture on either try the
/// change is refused once, with the old rate back, and there is no third wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_change_keeps_the_connection_and_the_clock_on_either_try() {
    let name = "a_rate_change_keeps_the_connection_and_the_clock_on_either_try";
    if !in_own_process(module_path!(), name) {
        return;
    }
    for (silences, phase, fps) in [
        (1, ConfigChangePhase::Applied, 25.0),
        (2, ConfigChangePhase::Reverted, 30.0),
    ] {
        let fixture = Fixture::new();
        let camera = bench(fixture.root());
        let receiver = Receiver::listen();
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let sound = serde_json::json!({"codec": "aac", "inputs": [
            {"input_id": "silence", "silent": true, "tracks": [1]}
        ]});
        params.audio = Some(serde_json::from_value(sound).unwrap());
        let engine = program_engine(&fixture, &mut params, Some(&receiver));
        *engine.device_registry_guard() = registry_with_devices(vec![camera]);
        engine.set_bus(cerastream_ipc::EventBus::new());
        engine.start(params.clone()).await.unwrap();
        engine.force_known_good(params);
        let stream = engine.inner.lock().current_stream();
        receiver.expect_program(&engine);

        silent(CHECK, silences, || ());
        let mut events = engine.bus.get().unwrap().subscribe();
        let asked = Instant::now();
        let result = change(&engine, rate()).await;
        let took = asked.elapsed();
        eprintln!("{silences} silent: {:?} after {took:?}", result.phase);
        assert_eq!(
            (result.phase, result.state),
            (phase, StreamState::Streaming)
        );
        let waited = START_PROBE_TIMEOUT * u32::try_from(silences).unwrap();
        assert!(took >= waited && took < waited + BESIDES, "{took:?}");
        let (now, live_rate) = {
            let inner = engine.inner.lock();
            let rate = inner.session.as_ref().unwrap().encode_framerate;
            (inner.current_stream(), rate)
        };
        assert_eq!((now, live_rate), (stream, fps));
        // Without a picture, the restored stream opens A for its own check and then to play.
        assert_eq!(opened_ports().len() - CHECK, silences + 2);
        let mut verdicts = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::ConfigChange { phase, .. } = event.params {
                verdicts.push(phase);
            }
        }
        assert_eq!(verdicts, [ConfigChangePhase::Applying, phase]);

        receiver.expect_program(&engine);
        engine.stop(None).await.unwrap();
        receiver.expect_closed();
        receiver.check_timeline();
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
    for (size, restoring, plays, opens) in [
        (true, false, true, 3),
        (false, false, true, 3),
        (true, true, false, 1),
        (false, true, false, 1),
    ] {
        let fixture = Fixture::new();
        let (primary, secondary) = (bench(fixture.root()), h265_camera());
        let engine = engine_with(&fixture, vec![primary.clone(), secondary.clone()]);
        {
            let mut inner = engine.inner.lock();
            inner.change_in_flight = true;
            inner.rebuild.resized = size;
            inner.rebuild.new_rate = !size;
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
            "size {size}, restoring {restoring}: {:?}",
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
    let pick = || serde_json::json!({"input_id": A});
    type Refusal = fn(&mut Bus);
    // One check of the new settings, then what the rollback opens.
    let cases: [(&str, serde_json::Value, Refusal, usize); 7] = [
        ("no picture from a pick", pick(), quiet, 1 + 2),
        ("new rate, ended before the limit", rate(), ends, 1 + 2),
        ("new rate, busy", rate(), busy, 1 + 1),
        ("new rate, failed negotiation", rate(), bad, 1 + 1),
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

/// Makes the change with A silent, and runs `cut` when its check `nth` has opened A.
/// Returns that check with the change's result.
async fn cut_into(
    engine: &Arc<Engine>,
    delta: serde_json::Value,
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
    let result = change(engine, delta).await;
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
    if in_own_process(module_path!(), "stop_cancels_the_second_try") {
        stop_cancels(size()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_the_second_try_of_a_rate_change() {
    let name = "stop_cancels_the_second_try_of_a_rate_change";
    if in_own_process(module_path!(), name) {
        stop_cancels(rate()).await;
    }
}

async fn stop_cancels(delta: serde_json::Value) {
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
        let (check, result) = cut_into(&engine, delta.clone(), nth, move || {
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
    if in_own_process(module_path!(), "an_unplug_cancels_the_second_try") {
        unplug_cancels(size()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unplug_cancels_the_second_try_of_a_rate_change() {
    let name = "an_unplug_cancels_the_second_try_of_a_rate_change";
    if in_own_process(module_path!(), name) {
        unplug_cancels(rate()).await;
    }
}

async fn unplug_cancels(delta: serde_json::Value) {
    for nth in [1, 2] {
        let fixture = Fixture::new();
        let engine = streaming(&fixture).await;
        let (check, result) = cut_into(&engine, delta.clone(), nth, unplug_a).await;
        stands_by(&engine, &result, nth).await;
        if nth == 2 {
            assert!(check.cut_short());
        }
    }
    // Unplugged between the tries: the first has let go of A, the second has not begun.
    let fixture = Fixture::new();
    let engine = streaming(&fixture).await;
    silent(CHECK, 1, || on_close(CHECK, unplug_a));
    let result = change(&engine, delta).await;
    stands_by(&engine, &result, 1).await;
}

/// The change is undone after `opens` checks, and the stream waits for A.
async fn stands_by(engine: &Engine, result: &ChangeConfigResult, opens: usize) {
    assert_eq!(
        (result.phase, result.state, opened_ports().len() - CHECK),
        (ConfigChangePhase::Reverted, StreamState::Streaming, opens),
        "{result:?}"
    );
    assert_eq!(active_input(engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(waiting(engine).0, [A]);
    engine.stop(None).await.expect("the stream stops");
}

/// One change at a time, also during the longer wait. The next one is taken as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_during_the_second_try_is_refused_at_once() {
    let name = "a_change_during_the_second_try_is_refused_at_once";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture).await;
    let (answered, answer) = tokio::sync::oneshot::channel();
    let (runtime, other) = (tokio::runtime::Handle::current(), Arc::clone(&engine));
    let (check, result) = cut_into(&engine, rate(), 2, move || {
        runtime.spawn(async move {
            let next = serde_json::from_value(size()).unwrap();
            let refused = other.change_config(next).await;
            answered.send((refused, Instant::now())).ok()
        });
    })
    .await;
    let (refused, at) = answer.await.unwrap();
    assert!(
        matches!(refused, Err(EngineError::AlreadyStreaming)),
        "{refused:?}"
    );
    assert!(at < check.closed && !check.cut_short(), "{result:?}");
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    let next = change(&engine, rate()).await;
    assert_eq!(next.phase, ConfigChangePhase::Applied, "{next:?}");
    engine.stop(None).await.expect("the stream stops");
}
