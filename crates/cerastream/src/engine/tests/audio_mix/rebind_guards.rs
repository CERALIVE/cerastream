//! Guards around a live re-bind: the encoder boundary, shared tracks, the meter identity
//! and the session that owns the graph.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::json;

use super::super::harness::*;
use super::live_harness::Live;
use super::rebind::{encoder_window, source_and_mic};

also_on_pipewire!(
    audio_mix_rebind_refuses_when_old_audio_cannot_leave_the_encoder_input,
    audio_mix_refused_rebind_keeps_a_shared_track_single,
    audio_mix_refused_rebind_leaves_no_branch_on_the_shared_capture,
    audio_mix_rebind_waits_out_audio_queued_under_a_larger_delay,
    audio_mix_rebind_never_feeds_a_shared_track_twice_while_arming,
    audio_mix_program_meter_never_names_a_card_it_no_longer_carries,
    audio_mix_program_meter_names_no_card_while_the_old_audio_drains,
    audio_mix_a_queued_noop_rebind_is_refused_once_stop_retires_the_mix,
    audio_mix_stop_during_the_drain_refuses_the_rebind,
    audio_mix_stop_while_a_capture_opens_waits_for_it_and_releases_it,
    audio_mix_stop_does_not_wait_out_an_open_that_takes_too_long,
    audio_mix_released_capture_stays_stopped_through_a_pipeline_state_change,
    audio_mix_stop_between_the_swap_and_the_reply_refuses_the_rebind,
    audio_mix_stop_while_the_old_capture_closes_refuses_the_rebind,
    audio_mix_stop_completed_during_the_drain_refuses_the_rebind,
    audio_mix_rebind_is_refused_once_stop_has_begun,
);

pub fn refused_with(error: &EngineError, token: &str) -> bool {
    matches!(error, EngineError::ParamsInvalid(message)
        if message.split(':').next() == Some(token))
}

/// Stalls Track 1 at its encoder input; the returned probe id releases it.
pub fn stall_encoder(live: &Live) -> (gst::Pad, gst::PadProbeId) {
    let encoder = live
        .h
        .pipeline
        .by_name("a_delay")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .peer()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let probe = encoder
        .add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
            move |_, _| {
                let _ = tx.send(());
                gst::PadProbeReturn::Ok
            },
        )
        .unwrap();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("encoder input blocked");
    (encoder, probe)
}

pub type Events = tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::events::EventEnvelope>>;

pub fn subscribe(live: &Live) -> Events {
    live.h.engine.bus.get().unwrap().subscribe()
}

pub fn poll_once(request: std::pin::Pin<&mut impl std::future::Future>) -> bool {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    std::future::Future::poll(request, &mut context).is_ready()
}

/// Stop retired the mix, so the re-bind is refused and no client hears of a switch.
pub fn refused_unheard(
    outcome: Result<cerastream_ipc::messages::SwitchAudioResult, EngineError>,
    events: &mut Events,
) {
    let switches = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|envelope| matches!(envelope.params, Event::Switch { .. }))
        .count();
    assert_eq!(
        (
            outcome
                .as_ref()
                .is_err_and(|error| refused_with(error, "audio-mix-inactive")),
            switches
        ),
        (true, 0),
        "{outcome:?}"
    );
}

/// The re-bind held at a step got there.
pub async fn reached(step: tokio::sync::oneshot::Receiver<()>) {
    tokio::time::timeout(Duration::from_secs(5), step)
        .await
        .expect("the re-bind never got to its step")
        .expect("the step is held");
}

#[tokio::test]
async fn pipewire_rebind_redistributes_preconfigured_latency_on_swap_and_restore() {
    use crate::engine::audio_bridge::tests::NEXT_CAPTURE_DELAY;

    let _backend = OnPipeWire::new();
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 500), 400.0) > -30.0);
    let pipeline = &live.h.pipeline;
    let leg = pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let binding = || leg.peer().unwrap().parent_element().unwrap().name();
    let original = binding();
    let (tx, rx) = mpsc::channel();
    let observed = leg.clone();
    pipeline.connect_do_latency(move |_| {
        if let Some(tee) = observed.peer().and_then(|pad| pad.parent_element()) {
            let _ = tx.send(tee.name());
        }
        Ok(())
    });
    let delay = gst::ClockTime::from_mseconds(48);
    live.h
        .on_source_open("C", move || NEXT_CAPTURE_DELAY.set(Some(delay)));
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let joined = binding();
    assert_ne!(joined, original);
    assert!(pipeline.iterate_recurse().into_iter().any(|element| {
        element
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .is_ok_and(|input| input.latency().0 == Some(delay))
    }));
    let on_join = rx.try_iter().collect::<Vec<_>>();

    // A failed drain must put the old latency back with the old capture.
    let (encoder, stall) = stall_encoder(&live);
    let outcome = live.rebind("source", "hw:CARD=A").await;
    encoder.remove_probe(stall);
    assert!(refused_with(
        &outcome.unwrap_err(),
        "audio-mix-drain-timeout"
    ));
    let restored = binding();
    assert_eq!(restored, joined);
    let on_refusal = rx.try_iter().collect::<Vec<_>>();
    assert!(
        on_join.contains(&joined),
        "join: {on_join:?}, refused swap then restore: {on_refusal:?}"
    );
    assert!(
        on_refusal
            .windows(2)
            .any(|pair| pair[0] != joined && pair[1] == joined),
        "refused swap then restore: {on_refusal:?}"
    );
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_refuses_when_old_audio_cannot_leave_the_encoder_input() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let before = live.h.engine.inner.lock().current_params.clone();
    let (encoder, stall) = stall_encoder(&live);
    let outcome = live.rebind("source", "hw:CARD=C").await;
    encoder.remove_probe(stall);
    let error = outcome.expect_err("old audio is still queued before the encoder input");
    assert!(refused_with(&error, "audio-mix-drain-timeout"), "{error:?}");
    assert_eq!(
        live.bound("source").await,
        "hw:CARD=A",
        "refused, so unchanged"
    );
    assert_eq!(live.h.engine.inner.lock().current_params, before);
    drop(live.h.mix.hold_turn().await);
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (1, 0));
    let deadline = Instant::now() + Duration::from_secs(15);
    while goertzel(&live.h.next_second(1, deadline), 400.0) <= -30.0 {
        assert!(Instant::now() < deadline, "the kept camera never came back");
    }
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_refused_rebind_keeps_a_shared_track_single() {
    // Longer than the program queue holds, so the swap's unmute is still pending when refused.
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=B", "tracks": [1], "delay_ms": 1500},
        {"input_id": "hw:CARD=B", "tracks": [1, 2]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 1000.0) > -30.0);
    let (encoder, stall) = stall_encoder(&live);
    let outcome = live.rebind("source", "hw:CARD=C").await;
    assert!(refused_with(
        &outcome.unwrap_err(),
        "audio-mix-drain-timeout"
    ));
    let mixer = live
        .h
        .pipeline
        .by_name("a_in_queue_0_1")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .peer()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    mixer.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let pts = info.buffer().unwrap().pts().unwrap().nseconds();
        let _ = tx.send((pts, pad.property::<bool>("mute")));
        gst::PadProbeReturn::Ok
    });
    let refused = live.h.running_ns();
    encoder.remove_probe(stall);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (pts, muted) = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the kept leg flows again");
        assert!(
            muted,
            "the shared track carries its device twice after the refusal"
        );
        if pts >= refused {
            break;
        }
    }
    assert_eq!(live.bound("source").await, "hw:CARD=B");
}

#[tokio::test]
async fn audio_mix_refused_rebind_leaves_no_branch_on_the_shared_capture() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let tee = live
        .h
        .pipeline
        .by_name("a_in_vol_1")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .peer()
        .unwrap()
        .parent_element()
        .unwrap();
    let branches = tee.num_src_pads();
    let (encoder, stall) = stall_encoder(&live);
    let outcome = live.rebind("source", "hw:CARD=B").await;
    encoder.remove_probe(stall);
    assert!(refused_with(
        &outcome.unwrap_err(),
        "audio-mix-drain-timeout"
    ));
    drop(live.h.mix.hold_turn().await);
    assert_eq!(
        tee.num_src_pads(),
        branches,
        "the refused branch stays open"
    );
    assert_eq!(live.bound("source").await, "hw:CARD=A");
}

#[tokio::test]
async fn audio_mix_rebind_waits_out_audio_queued_under_a_larger_delay() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1], "delay_ms": 500},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    let one = live.h.encoder_input(1);
    assert!(goertzel(&encoder_window(&one, 1_000_000_000, 1_500_000_000), 400.0) > -30.0);
    live.update(json!([{"input_id": "source", "delay_ms": 0}]))
        .await;
    live.rebind("source", "silence").await.unwrap();
    let replied = live.h.running_ns();
    let after = encoder_window(&one, replied, replied + 1_000_000_000);
    for (index, window) in after.as_chunks::<480>().0.iter().enumerate() {
        let db = goertzel(window, 400.0);
        assert!(
            db < -70.0,
            "old camera at the encoder {index}0ms after the reply: {db:.1}"
        );
    }
}

#[tokio::test]
async fn audio_mix_rebind_never_feeds_a_shared_track_twice_while_arming() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let pipeline = &live.h.pipeline;
    let volume = pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let mixer = pipeline
        .by_name("a_in_queue_0_1")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .peer()
        .unwrap();
    let owner = pipeline
        .by_name("a_in_queue_1_1")
        .unwrap()
        .static_pad("src")
        .unwrap();
    // First buffer of the new capture, by its timestamp, where the leg takes it.
    let joined = Arc::new(AtomicBool::new(false));
    let (first_tx, first_rx) = mpsc::channel();
    {
        let joined = Arc::clone(&joined);
        let sent = AtomicBool::new(false);
        volume.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let pts = info.buffer().unwrap().pts().unwrap();
            if joined.load(Ordering::SeqCst) && !sent.swap(true, Ordering::SeqCst) {
                let _ = first_tx.send(pts);
            }
            gst::PadProbeReturn::Ok
        });
    }
    // What Track 1's mixer takes from the leg, with the pad's mute when it arrives.
    let (mixed_tx, mixed_rx) = mpsc::channel();
    mixer.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let pts = info.buffer().unwrap().pts().unwrap();
        let _ = mixed_tx.send((pts, pad.property::<bool>("mute")));
        gst::PadProbeReturn::Ok
    });
    let (owner_tx, owner_rx) = mpsc::channel();
    owner.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let _ = owner_tx.send(());
        gst::PadProbeReturn::Ok
    });
    // The capture is linked, then the graph is held so suppression cannot be armed yet.
    let (linked_tx, linked_rx) = mpsc::channel();
    let (held_tx, held_rx) = mpsc::channel();
    let held_rx = Mutex::new(held_rx);
    let flag = Arc::clone(&joined);
    volume.connect_linked(move |_, _| {
        flag.store(true, Ordering::SeqCst);
        let _ = linked_tx.send(());
        let _ = held_rx.lock().unwrap().recv_timeout(Duration::from_secs(1));
    });
    let mix = live.h.mix.clone();
    let helper = thread::spawn(move || {
        linked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the capture is linked");
        while owner_rx.try_recv().is_ok() {}
        let graph = mix.hold_graph();
        held_tx.send(()).unwrap();
        for _ in 0..5 {
            owner_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the shared capture keeps flowing to its owner");
        }
        drop(graph);
    });
    live.rebind("hw:CARD=A", "hw:CARD=B").await.unwrap();
    helper.join().unwrap();
    let first = first_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the leg joins");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (pts, muted) = mixed_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the joined leg reaches Track 1's mixer");
        if pts == first {
            assert!(
                muted,
                "the joined leg's first buffer sounded twice on Track 1"
            );
            break;
        }
    }
}

/// The next program `audio-level` identity, after a tick that produced one.
pub fn program_identity(
    live: &Live,
    events: &mut tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::events::EventEnvelope>>,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        live.level("program_level", |_| true);
        live.h.engine.audio_meter_tick();
        let mut latest = None;
        while let Ok(envelope) = events.try_recv() {
            if let Event::AudioLevel { source, .. } = &envelope.params {
                latest = Some(serde_json::to_value(source).unwrap()["identity"].clone());
            }
        }
        if let Some(identity) = latest {
            return identity;
        }
        assert!(Instant::now() < deadline, "no program level event");
    }
}

/// The program level names `card` once it measures that card's audio, and no card before.
pub fn names_next(live: &Live, events: &mut Events, card: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let identity = program_identity(live, events);
        if identity == json!(card) {
            return;
        }
        assert_eq!(identity, json!(null));
        assert!(Instant::now() < deadline, "{card} was never named");
    }
}

#[tokio::test]
async fn audio_mix_program_meter_never_names_a_card_it_no_longer_carries() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=C", "tracks": [2]}
    ]}));
    let mut events = live.h.engine.bus.get().unwrap().subscribe();
    names_next(&live, &mut events, "card:A");
    live.rebind("hw:CARD=A", "hw:CARD=B").await.unwrap();
    names_next(&live, &mut events, "card:B");
    live.rebind("hw:CARD=A", "silence").await.unwrap();
    assert_eq!(program_identity(&live, &mut events), json!(null));
}

#[tokio::test]
async fn audio_mix_program_meter_names_no_card_while_the_old_audio_drains() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1], "delay_ms": 2000},
        {"input_id": "hw:CARD=C", "tracks": [2]}
    ]}));
    assert!(goertzel(&live.h.window(1, 2200, 2700), 400.0) > -30.0);
    let mut events = live.h.engine.bus.get().unwrap().subscribe();
    names_next(&live, &mut events, "card:A");
    let (draining, release) = live.h.mix.hold_at("draining");
    let mut request = Box::pin(live.rebind("hw:CARD=A", "hw:CARD=B"));
    assert!(!poll_once(request.as_mut()));
    reached(draining).await;
    assert_eq!(live.bound("hw:CARD=A").await, "hw:CARD=B");
    // Every level while the delayed audio of the old card is on its way out.
    let from = live.h.running_ns();
    while live.h.running_ns() < from + 1_200_000_000 {
        assert_eq!(program_identity(&live, &mut events), json!(null));
    }
    drop(release);
    request.await.unwrap();
    names_next(&live, &mut events, "card:B");
}

#[tokio::test]
async fn audio_mix_a_queued_noop_rebind_is_refused_once_stop_retires_the_mix() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let turn = live.h.mix.hold_turn().await;
    let mut request = Box::pin(live.rebind("source", "hw:CARD=A"));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let pending = std::future::Future::poll(request.as_mut(), &mut context);
    assert!(pending.is_pending(), "the request waits its turn");
    live.h.engine.stop(None).await.unwrap();
    drop(turn);
    let error = request
        .await
        .expect_err("Stop retired the mix this request was queued on");
    assert!(refused_with(&error, "audio-mix-inactive"), "{error:?}");
}

/// GPT medium 2 (R2 and the live audio re-bind): the mix fence is a camera path.
/// A client Stop accepted on the stream closes no session media at acceptance,
/// as at base, so a re-bind to another card queued on the mix still opens
/// through its fence until the stream's retirement retires it; only an operator
/// Stop retires it at once. (A re-bind to the card a leg already reads never
/// opens, so it cannot see the fence.)
#[tokio::test]
async fn audio_mix_a_client_stop_leaves_a_queued_rebind_to_the_retirement() {
    use crate::engine::change_policy::ChangeDeadlines;
    use cerastream_ipc::events::StopCause;

    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let legacy = crate::engine::start_attempt::LegacyStream::new().unwrap();
    let id = legacy.id.clone();
    live.h.engine.inner.lock().legacy_stream = Some(legacy);
    live.h.engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let turn = live.h.mix.hold_turn().await;
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()), "the request waits its turn");
    // The harness engine has no runner: acceptance is all that happens.
    live.h
        .engine
        .stop_targeted(id, StopCause::Client, None)
        .await
        .unwrap();
    drop(turn);
    request
        .await
        .expect("a client Stop's acceptance retired the audio mix");
}

#[tokio::test]
async fn audio_mix_stop_during_the_drain_refuses_the_rebind() {
    // Two seconds of delay: the drain is bound by that and the queues, over five seconds.
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1], "delay_ms": 2000},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 1000.0) > -30.0);
    let (_encoder, _stall) = stall_encoder(&live);
    let (draining, release) = live.h.mix.hold_at("draining");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(draining).await;
    drop(release);
    live.h.engine.stop(None).await.unwrap();
    assert_eq!(live.h.capturing(), Vec::<String>::new(), "outlived Stop");
    let error = tokio::time::timeout(Duration::from_secs(3), request)
        .await
        .expect("Stop ends the drain")
        .expect_err("Stop retired the session during the drain");
    assert!(refused_with(&error, "audio-mix-inactive"), "{error:?}");
    for element in live.h.pipeline.iterate_recurse() {
        let element = element.unwrap();
        assert_eq!(
            element.current_state(),
            gst::State::Null,
            "{}",
            element.name()
        );
    }
}

#[tokio::test]
async fn audio_mix_stop_while_a_capture_opens_waits_for_it_and_releases_it() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let (opening_tx, opening) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    // The last element an open adds: on PipeWire its bridge already captures.
    live.h.pipeline.connect_element_added(move |_, element| {
        if element.name().starts_with("a_cap_tee_") {
            let _ = opening_tx.send(());
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(20));
        }
    });
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    opening
        .recv_timeout(Duration::from_secs(5))
        .expect("the re-bind opens its capture");
    let mut stop = Box::pin(live.h.engine.stop(None));
    tokio::time::timeout(Duration::from_secs(1), stop.as_mut())
        .await
        .expect_err("Stop returned while a capture was opening");
    drop(release);
    stop.await.unwrap();
    assert_eq!(live.h.capturing(), Vec::<String>::new(), "outlived Stop");
    let error = request
        .await
        .expect_err("Stop retired the session during the open");
    assert!(refused_with(&error, "audio-mix-inactive"), "{error:?}");
    assert_eq!(live.h.captures("C"), 0, "the opened capture is released");
    for element in live.h.pipeline.iterate_recurse() {
        let element = element.unwrap();
        assert_eq!(
            element.current_state(),
            gst::State::Null,
            "{}",
            element.name()
        );
    }
}

/// A config change must be torn down in five seconds, so a card that will not open is not
/// waited for: its late capture closes itself.
#[tokio::test]
async fn audio_mix_stop_does_not_wait_out_an_open_that_takes_too_long() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = subscribe(&live);
    let (opening_tx, opening) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    live.h.pipeline.connect_element_added(move |_, element| {
        if element.name().starts_with("a_cap_tee_") {
            let _ = opening_tx.send(());
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }
    });
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    opening
        .recv_timeout(Duration::from_secs(5))
        .expect("the re-bind opens its capture");
    tokio::time::timeout(Duration::from_secs(5), live.h.engine.stop(None))
        .await
        .expect("Stop waits for that open without end")
        .unwrap();
    drop(release);
    refused_unheard(request.await, &mut events);
    assert_eq!(live.h.captures("C"), 0, "the late capture is taken out");
    assert_eq!(live.h.capturing(), Vec::<String>::new(), "and stopped");
}

#[tokio::test]
async fn audio_mix_released_capture_stays_stopped_through_a_pipeline_state_change() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut capture = vec![live.h.capture_switch(0)];
    let mut next = 0;
    while let Some(element) = capture.get(next).cloned() {
        next += 1;
        capture.extend(
            element
                .sink_pads()
                .iter()
                .filter_map(|pad| pad.peer()?.parent_element()),
        );
    }
    // The pipeline settles into PLAYING again as each element stops, before it is removed.
    let names: Vec<_> = capture.iter().map(|element| element.name()).collect();
    let (raced_tx, raced) = mpsc::channel();
    let bus = live.h.pipeline.bus().unwrap();
    bus.unset_sync_handler();
    let pipeline = live.h.pipeline.downgrade();
    let watched = names.clone();
    bus.set_sync_handler(move |_, message| {
        if let gst::MessageView::StateChanged(change) = message.view() {
            let name = message.src().map(gst::prelude::GstObjectExt::name);
            if let Some(name) = name.filter(|name| watched.contains(name)) {
                if change.current() == gst::State::Null {
                    pipeline
                        .upgrade()
                        .unwrap()
                        .set_state(gst::State::Playing)
                        .unwrap();
                    let _ = raced_tx.send(name);
                }
            }
        }
        gst::BusSyncReply::Pass
    });
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let raced: Vec<_> = raced.try_iter().collect();
    assert!(names.iter().all(|name| raced.contains(name)), "{raced:?}");
    let running: Vec<_> = capture
        .iter()
        .filter(|element| element.current_state() != gst::State::Null)
        .map(|element| element.name())
        .collect();
    for element in &capture {
        element.set_state(gst::State::Null).unwrap();
    }
    assert!(
        running.is_empty(),
        "released but running again: {running:?}"
    );
}

#[tokio::test]
async fn audio_mix_stop_between_the_swap_and_the_reply_refuses_the_rebind() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = subscribe(&live);
    let (finished, release) = live.h.mix.hold_at("finished");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    // The swap, its drain and the close of the old capture are all done.
    reached(finished).await;
    drop(release);
    live.h.engine.stop(None).await.unwrap();
    refused_unheard(request.await, &mut events);
}

#[tokio::test]
async fn audio_mix_stop_while_the_old_capture_closes_refuses_the_rebind() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = subscribe(&live);
    let (closing_tx, closing) = mpsc::channel();
    let (stopped, stopped_rx) = mpsc::channel::<()>();
    let stopped_rx = Mutex::new(stopped_rx);
    live.h.pipeline.connect_element_removed(move |_, element| {
        if element.name().starts_with("a_cap_tee_") {
            let _ = closing_tx.send(());
            let _ = stopped_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
        }
    });
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    closing
        .recv_timeout(Duration::from_secs(5))
        .expect("the old capture closes");
    let (retired, finish_stop) = live.h.mix.hold_at("before-program-eos");
    let mut stop = Box::pin(live.h.engine.stop(None));
    tokio::select! {
        biased;
        answer = &mut stop => panic!("Stop replied before verified release: {answer:?}"),
        () = reached(retired) => {}
    }
    assert!(
        !poll_once(stop.as_mut()),
        "Stop replied with the old close held"
    );
    drop(stopped);
    drop(finish_stop);
    stop.await.unwrap();
    refused_unheard(request.await, &mut events);
}

#[tokio::test]
async fn audio_mix_stop_completed_during_the_drain_refuses_the_rebind() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = subscribe(&live);
    let old_tee = live
        .h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .peer()
        .unwrap()
        .parent_element()
        .unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&requests);
    old_tee.connect_pad_added(move |_, pad| {
        if pad.direction() == gst::PadDirection::Src {
            observed.fetch_add(1, Ordering::Relaxed);
        }
    });
    let (draining, release) = live.h.mix.hold_at("draining");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(draining).await;
    live.h.engine.stop(None).await.unwrap();
    assert!(!poll_once(request.as_mut()), "still in its drain");
    drop(release);
    let result = request.await;
    assert_eq!(
        requests.load(Ordering::Relaxed),
        0,
        "the refused drain must not restore a pad on the retired capture"
    );
    refused_unheard(result, &mut events);
}

#[tokio::test]
async fn audio_mix_rebind_is_refused_once_stop_has_begun() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = subscribe(&live);
    live.h.engine.inner.lock().state = cerastream_ipc::messages::StreamState::Stopping;
    for device in ["hw:CARD=A", "hw:CARD=C"] {
        refused_unheard(live.rebind("source", device).await, &mut events);
    }
}
