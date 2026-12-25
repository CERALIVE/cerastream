//! Source follow: a running mix leg re-binds to another device or to silence.
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cerastream_ipc::dispatch::{handle_method, Dispatch, HandshakeConfig};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StreamState;
use gstreamer::prelude::*;
use serde_json::{json, Value};

use super::super::{card, engine, harness::*, params};
use super::live_harness::Live;

also_on_pipewire!(
    audio_mix_rebind_source_follows_the_new_device_without_rebuilding,
    audio_mix_rebind_to_silence_leaves_the_mic_untouched,
    audio_mix_rebind_of_a_silent_source_leg_brings_the_camera_in,
    audio_mix_start_source_leg_on_a_device_leg_opens_one_capture,
    audio_mix_shared_capture_feeds_an_overlapping_track_once,
    audio_mix_rebind_onto_another_legs_device_shares_its_capture,
    audio_mix_source_leg_carries_embedded_audio_under_its_own_id,
    audio_mix_rebind_reply_follows_the_last_old_sample_at_the_encoder,
    audio_mix_rebound_leg_stays_silent_while_its_old_capture_drops_and_recovers,
    audio_mix_rebind_to_an_unknown_device_changes_nothing,
    audio_mix_rebind_refusals_are_typed,
    audio_mix_rebind_during_a_rebind_ends_on_the_last_request,
    audio_mix_rebind_survives_a_dropped_request,
    audio_mix_stop_during_a_rebind_leaves_nothing_running,
    audio_mix_repeated_rebinds_release_every_capture_they_open,
    audio_mix_rebind_is_kept_for_rebuilds_and_reconnects,
    audio_mix_rebind_payloads_of_the_ui_pass_the_dispatcher,
);

pub fn source_and_mic(device: &str) -> Value {
    json!({"inputs": [
        {"input_id": "source", "device": device, "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]})
}

fn now_ms(h: &Harness) -> u64 {
    h.running_ns() / 1_000_000
}

pub fn always_audible(samples: &[f64], frequency: f64, what: &str) {
    for (index, window) in samples.as_chunks::<4800>().0.iter().enumerate() {
        let db = goertzel(window, frequency);
        assert!(
            db > -30.0,
            "{what}: {frequency}Hz dropped at {index}00ms ({db:.1})"
        );
    }
}

fn single_feed_db() -> f64 {
    let h = Harness::new(json!({"inputs": [{"input_id": "hw:CARD=B", "tracks": [1]}]}));
    h.play();
    tone_db(&h.window(1, 200, 1200), 1000.0)
}

pub fn encoder_window(rx: &mpsc::Receiver<Timed>, from_ns: u64, to_ns: u64) -> Vec<f64> {
    const SAMPLE_NS: u64 = 1_000_000_000 / 48_000;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut samples = Vec::new();
    loop {
        let chunk = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("encoder input samples");
        if chunk.start_ns >= to_ns {
            let expected = usize::try_from((to_ns - from_ns) / SAMPLE_NS).unwrap();
            assert!(
                samples.len() + 4800 >= expected,
                "{} of {expected}",
                samples.len()
            );
            return samples;
        }
        for (index, sample) in chunk.samples.iter().enumerate() {
            let at = chunk.start_ns + u64::try_from(index).unwrap() * SAMPLE_NS;
            if (from_ns..to_ns).contains(&at) {
                samples.push(*sample);
            }
        }
    }
}

#[tokio::test]
async fn audio_mix_rebind_source_follows_the_new_device_without_rebuilding() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    let before = live.h.window(1, 200, 1200);
    assert!(
        goertzel(&before, 400.0) > -30.0,
        "Start captured the Source device"
    );
    assert!(goertzel(&before, 1000.0) > -30.0);
    let from = now_ms(&live.h);
    let reply = live.rebind("source", "hw:CARD=C").await.unwrap();
    let replied = now_ms(&live.h);
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        json!({"active_audio_input": "source", "mode": "manual", "bound_device": "hw:CARD=C"})
    );
    let span = live.h.window(1, from, replied + 1000);
    always_audible(&span, 1000.0, "mic across the re-bind");
    let after = &span[usize::try_from(replied - from).unwrap() * 48..];
    let (old, new) = (goertzel(after, 400.0), goertzel(after, 600.0));
    eprintln!("audio_mix_rebind 400Hz={old:.1} 600Hz={new:.1}dBFS after the reply");
    absent(after, 400.0, "previous camera");
    assert!(new > -30.0, "new camera not on air: {new}");
    assert_eq!(live.bound("source").await, "hw:CARD=C");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (0, 1));
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_to_silence_leaves_the_mic_untouched() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let from = now_ms(&live.h);
    let reply = live.rebind("source", "silence").await.unwrap();
    let replied = now_ms(&live.h);
    assert_eq!(reply.bound_device.as_deref(), Some("silence"));
    let span = live.h.window(1, from, replied + 1000);
    always_audible(&span, 1000.0, "mic across the re-bind to silence");
    let after = &span[usize::try_from(replied - from).unwrap() * 48..];
    absent(after, 400.0, "the silenced camera");
    assert_eq!(live.bound("source").await, "silence");
    assert_eq!(live.h.captures("A"), 0, "the released camera is closed");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_of_a_silent_source_leg_brings_the_camera_in() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "silent-source", "silent": true, "tracks": [1], "gain_db": -6.0},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    let before = live.h.window(1, 200, 1200);
    absent(&before, 400.0, "the camera before its re-bind");
    assert!(goertzel(&before, 1000.0) > -30.0);
    assert_eq!(live.bound("silent-source").await, "silence");
    let from = now_ms(&live.h);
    live.rebind("silent-source", "hw:CARD=A").await.unwrap();
    let replied = now_ms(&live.h);
    let span = live.h.window(1, from, replied + 1000);
    always_audible(&span, 1000.0, "mic across the silent-source re-bind");
    let after = &span[usize::try_from(replied - from).unwrap() * 48..];
    let level = tone_db(after, 400.0);
    assert!(
        (level + 18.0).abs() < 2.0,
        "the leg keeps its gain: {level}"
    );
    let state = live.mix_state().await.inputs.remove(0);
    assert_eq!((state.gain_db, state.tracks), (-6.0, Some(vec![1])));
    assert_eq!(live.bound("silent-source").await, "hw:CARD=A");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_start_source_leg_on_a_device_leg_opens_one_capture() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=B", "tracks": [2]},
        {"input_id": "source", "device": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert_eq!(live.h.captures("B"), 1, "one open per physical device");
    for track in [1, 2] {
        assert!(goertzel(&live.h.window(track, 200, 1200), 1000.0) > -30.0);
    }
    assert_eq!(live.bound("source").await, "hw:CARD=B");
    assert_eq!(live.bound("hw:CARD=B").await, "hw:CARD=B");
}

#[tokio::test]
async fn audio_mix_shared_capture_feeds_an_overlapping_track_once() {
    let single = single_feed_db();
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=B", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1, 2]}
    ]}));
    let shared = tone_db(&live.h.window(1, 200, 1200), 1000.0);
    eprintln!("audio_mix shared Track 1={shared:.2} single feed={single:.2}dBFS");
    assert!(
        (shared - single).abs() <= 1.0,
        "summed twice: {shared} vs {single}"
    );
    assert_eq!(live.h.captures("B"), 1);
    let from = now_ms(&live.h);
    live.rebind("source", "hw:CARD=A").await.unwrap();
    let away = now_ms(&live.h);
    let apart = live.h.window(1, away, away + 1000);
    assert!(goertzel(&apart, 400.0) > -30.0, "Source on its own camera");
    always_audible(&apart, 1000.0, "device leg keeps Track 1");
    live.rebind("source", "hw:CARD=B").await.unwrap();
    let back = now_ms(&live.h);
    let again = live.h.window(1, back, back + 1000);
    let rejoined = tone_db(&again, 1000.0);
    assert!(
        (rejoined - single).abs() <= 1.0,
        "summed twice: {rejoined} vs {single}"
    );
    absent(&again, 400.0, "the camera Source left");
    assert_eq!((live.h.captures("A"), live.h.captures("B")), (0, 1));
    always_audible(&live.h.window(2, from, back + 1000), 1000.0, "Track 2");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_onto_another_legs_device_shares_its_capture() {
    let single = single_feed_db();
    let live = Live::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let from = now_ms(&live.h);
    live.rebind("hw:CARD=A", "hw:CARD=B").await.unwrap();
    let replied = now_ms(&live.h);
    let span = live.h.window(1, from, replied + 1000);
    always_audible(&span, 1000.0, "mic while another leg joins its capture");
    let after = &span[usize::try_from(replied - from).unwrap() * 48..];
    absent(after, 400.0, "the device the leg left");
    let level = tone_db(after, 1000.0);
    assert!(
        (level - single).abs() <= 1.0,
        "summed twice: {level} vs {single}"
    );
    assert_eq!((live.h.captures("A"), live.h.captures("B")), (0, 1));
    assert_eq!(live.bound("hw:CARD=A").await, "hw:CARD=B");
}

#[tokio::test]
async fn audio_mix_source_leg_carries_embedded_audio_under_its_own_id() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "embedded", "tracks": [1]}
    ]}));
    absent(
        &live.h.window(1, 0, 200),
        1000.0,
        "embedded audio before it arrives",
    );
    live.h.attach_embedded_tone();
    let deadline = Instant::now() + Duration::from_secs(3);
    while goertzel(&live.h.next_second(1, deadline), 1000.0) <= -30.0 {
        assert!(
            Instant::now() < deadline,
            "embedded audio never reached Source"
        );
    }
    assert_eq!(live.bound("source").await, "embedded");
}

#[test]
fn audio_mix_production_network_session_routes_embedded_audio_to_the_source_leg() {
    let engine = engine();
    let mut start = params(json!({"codec": "opus", "inputs": [
        {"input_id": "source", "device": "embedded", "tracks": [1]}
    ]}));
    start.pipeline = "srt".into();
    let session = engine.build_session(&start).unwrap();
    let _stop = PipelineStop(session.pipeline.clone());
    assert!(session.pipeline.by_name("a_in_embedded_head").is_some());
    assert!(
        super::super::super::network::network_embedded_audio_enabled(
            &cerastream_core::sources::InputKind::SrtIngest { port: 9000 },
            start.audio.as_ref()
        )
    );
}

#[tokio::test]
async fn audio_mix_rebind_reply_follows_the_last_old_sample_at_the_encoder() {
    let live = Live::new(json!({"delay_ms": 1000, "inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1], "delay_ms": 500},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    let (one, two) = (live.h.encoder_input(1), live.h.encoder_input(2));
    let before = encoder_window(&one, 2_000_000_000, 2_500_000_000);
    assert!(
        goertzel(&before, 400.0) > -30.0,
        "the delayed camera reaches the encoder"
    );
    let from = live.h.running_ns();
    live.rebind("source", "silence").await.unwrap();
    let replied = live.h.running_ns();
    let after = encoder_window(&one, replied, replied + 1_000_000_000);
    for (index, window) in after.as_chunks::<480>().0.iter().enumerate() {
        let db = goertzel(window, 400.0);
        assert!(
            db < -70.0,
            "previous camera at the encoder {index}0ms after the reply: {db:.1}"
        );
    }
    eprintln!(
        "audio_mix_rebind drain: reply {}ms after the request",
        (replied - from) / 1_000_000
    );
    let track_two = encoder_window(&two, from, replied + 1_000_000_000);
    always_audible(&track_two, 1000.0, "Track 2 across the drain");
}

#[tokio::test]
async fn audio_mix_rebound_leg_stays_silent_while_its_old_capture_drops_and_recovers() {
    let live = Live::new(json!({"inputs": [
        {"input_id": "source", "device": "hw:CARD=B", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    for track in [1, 2] {
        assert!(goertzel(&live.h.window(track, 200, 1200), 1000.0) > -30.0);
    }
    live.rebind("source", "silence").await.unwrap();
    let replied = now_ms(&live.h);
    assert_eq!(live.h.captures("B"), 1, "the device leg keeps the capture");
    let registry = live.h.engine.device_registry();
    let now = Instant::now();
    registry.lock().unwrap().observe_removed("hw:CARD=B", now);
    registry.lock().unwrap().flush(now);
    live.h.stop_source("B");
    let deadline = Instant::now() + Duration::from_secs(6);
    while goertzel(&live.h.next_second(2, deadline), 1000.0) >= -70.0 {
        assert!(Instant::now() < deadline, "device leg never failed over");
    }
    let now = Instant::now();
    registry.lock().unwrap().observe_added(card("B"), now);
    registry.lock().unwrap().flush(now);
    let deadline = Instant::now() + Duration::from_secs(12);
    while goertzel(&live.h.next_second(2, deadline), 1000.0) <= -30.0 {
        assert!(Instant::now() < deadline, "device leg never recovered");
    }
    let recovered = now_ms(&live.h);
    let track_one = live.h.window(1, replied, recovered);
    for (index, window) in track_one.as_chunks::<4800>().0.iter().enumerate() {
        assert!(
            goertzel(window, 1000.0) < -70.0,
            "re-bound leg re-selected at {index}00ms"
        );
    }
    eprintln!(
        "audio_mix_rebind recovery observed {}ms after the re-bind",
        recovered - replied
    );
}

#[tokio::test]
async fn audio_mix_reserved_ids_need_their_flag_or_device() {
    for id in ["silence", "silent-source", "source"] {
        let engine = engine();
        let start = params(json!({"inputs": [{"input_id": id, "tracks": [1]}]}));
        let error = engine.start(start).await.unwrap_err();
        assert!(
            matches!(&error, EngineError::AudioDeviceNotFound(named) if named == id),
            "{error:?}"
        );
        assert!(engine.inner.lock().session.is_none());
    }
}

#[tokio::test]
async fn audio_mix_rebind_to_an_unknown_device_changes_nothing() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    let before = live.h.engine.inner.lock().current_params.clone();
    let error = live.rebind("source", "hw:CARD=NOPE").await.unwrap_err();
    assert!(
        matches!(&error, EngineError::AudioDeviceNotFound(id) if id == "hw:CARD=NOPE"),
        "{error:?}"
    );
    let refusal = handle_method(
        &live.h.engine,
        &HandshakeConfig::default(),
        true,
        "switch-audio",
        Some(json!({"audio_input_id": "hw:CARD=NOPE", "input_id": "source"})),
    )
    .await
    .unwrap_err();
    let wire = serde_json::to_value(refusal.into_response(None)).unwrap();
    assert_eq!(
        wire["error"]["data"]["code"],
        "cerastream.audio.device_not_found"
    );
    assert_eq!(live.h.engine.inner.lock().current_params, before);
    assert_eq!(live.bound("source").await, "hw:CARD=A");
    assert_eq!(live.h.captures("A"), 1);
    let now = now_ms(&live.h);
    assert!(goertzel(&live.h.window(1, now, now + 1000), 400.0) > -30.0);
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_refusals_are_typed() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    let unknown_leg = live.rebind("camera-two", "silence").await.unwrap_err();
    assert!(matches!(&unknown_leg, EngineError::AudioDeviceNotFound(id) if id == "camera-two"));
    let no_embedded = live.rebind("source", "embedded").await.unwrap_err();
    assert!(matches!(&no_embedded, EngineError::AudioDeviceNotFound(id) if id == "embedded"));
    assert_eq!(live.bound("source").await, "hw:CARD=A");
    let legacy = live
        .h
        .engine
        .switch_audio(serde_json::from_value(json!({"audio_input_id": "hw:CARD=A"})).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(legacy, EngineError::ParamsInvalid(message)
        if message.split(':').next() == Some("audio-mix-active")));
    let idle = engine();
    let inactive = idle
        .switch_audio(
            serde_json::from_value(json!({"audio_input_id": "silence", "input_id": "source"}))
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(inactive, EngineError::ParamsInvalid(message)
        if message.split(':').next() == Some("audio-mix-inactive")));
}

#[tokio::test]
async fn audio_mix_rebind_during_a_rebind_ends_on_the_last_request() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let (first, second) = tokio::join!(
        live.rebind("source", "hw:CARD=C"),
        live.rebind("source", "silence")
    );
    assert_eq!(first.unwrap().bound_device.as_deref(), Some("hw:CARD=C"));
    assert_eq!(second.unwrap().bound_device.as_deref(), Some("silence"));
    let replied = now_ms(&live.h);
    let after = live.h.window(1, replied, replied + 1000);
    absent(&after, 400.0, "the camera re-bound away from");
    absent(&after, 600.0, "the camera re-bound away from again");
    always_audible(&after, 1000.0, "mic after back-to-back re-binds");
    assert_eq!(live.bound("source").await, "silence");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (0, 0));
}

#[tokio::test]
async fn audio_mix_rebind_survives_a_dropped_request() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    {
        let mut request = std::pin::pin!(live.rebind("source", "hw:CARD=C"));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        // One poll submits the job; dropping the request is a client disconnect.
        let _ = std::future::Future::poll(request.as_mut(), &mut context);
    }
    live.rebind("source", "hw:CARD=C").await.unwrap();
    assert_eq!(live.bound("source").await, "hw:CARD=C");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (0, 1));
    let saved = live.h.engine.inner.lock().current_params.clone().unwrap();
    assert_eq!(
        saved.audio.unwrap().inputs.unwrap()[0].device.as_deref(),
        Some("hw:CARD=C"),
        "a disconnect must not lose the applied binding"
    );
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_stop_during_a_rebind_leaves_nothing_running() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let mut events = live.h.engine.bus.get().unwrap().subscribe();
    let (rebound, stopped) =
        tokio::join!(live.rebind("source", "hw:CARD=C"), live.h.engine.stop(None));
    stopped.unwrap();
    let order: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match &envelope.params {
            Event::Switch { .. } => Some("switch"),
            Event::Status {
                state: StreamState::Stopping,
                ..
            } => Some("stopping"),
            _ => None,
        })
        .collect();
    let expected: &[&str] = match &rebound {
        Ok(_) => &["switch", "stopping"],
        Err(_) => &["stopping"],
    };
    assert_eq!(order, expected, "a switch is only heard before Stop");
    if let Err(error) = rebound {
        assert!(
            matches!(&error, EngineError::ParamsInvalid(message)
            if message.split(':').next() == Some("audio-mix-inactive")),
            "{error:?}"
        );
    }
    for element in live.h.pipeline.iterate_recurse() {
        let element = element.unwrap();
        assert_eq!(
            element.current_state(),
            gstreamer::State::Null,
            "{} outlived Stop",
            element.name()
        );
    }
    assert_eq!(live.h.capturing(), Vec::<String>::new(), "outlived Stop");
    let inactive = live.rebind("source", "silence").await.unwrap_err();
    assert!(matches!(inactive, EngineError::ParamsInvalid(message)
        if message.split(':').next() == Some("audio-mix-inactive")));
}

#[tokio::test]
async fn audio_mix_repeated_rebinds_release_every_capture_they_open() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 1200), 400.0) > -30.0);
    let count = |live: &Live| live.h.pipeline.iterate_recurse().into_iter().count();
    let elements = count(&live);
    for _ in 0..5 {
        live.rebind("source", "hw:CARD=C").await.unwrap();
        live.rebind("source", "hw:CARD=A").await.unwrap();
    }
    assert_eq!(count(&live), elements, "a re-bind leaks pipeline elements");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (1, 0));
    let now = now_ms(&live.h);
    let after = live.h.window(1, now, now + 1000);
    assert!(goertzel(&after, 400.0) > -30.0, "Source after ten re-binds");
    absent(&after, 600.0, "the camera re-bound away from");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_is_kept_for_rebuilds_and_reconnects() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let (current, intended) = {
        let inner = live.h.engine.inner.lock();
        (
            inner.current_params.clone().unwrap(),
            inner.intent.intended.clone().unwrap(),
        )
    };
    for saved in [&current, &intended] {
        let source = &saved.audio.as_ref().unwrap().inputs.as_ref().unwrap()[0];
        assert_eq!(source.device.as_deref(), Some("hw:CARD=C"));
    }
    let h = Harness::new(serde_json::to_value(current.audio.unwrap()).unwrap());
    h.play();
    let samples = h.window(1, 200, 1200);
    assert!(
        goertzel(&samples, 600.0) > -30.0,
        "rebuild reopens the re-bound camera"
    );
    assert_eq!((h.captures("A"), h.captures("C")), (0, 1));
    absent(&samples, 400.0, "the camera Start had");
    drop(h);
    live.rebind("source", "silence").await.unwrap();
    let saved = live.h.engine.inner.lock().current_params.clone().unwrap();
    let source = &saved.audio.unwrap().inputs.unwrap()[0];
    assert_eq!(
        (source.silent, source.device.as_deref()),
        (Some(true), None)
    );
}

#[tokio::test]
async fn audio_mix_rebind_payloads_of_the_ui_pass_the_dispatcher() {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    let fixture = |name: &str| -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cerastream-ipc/tests/fixtures/ipc")
            .join(name);
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    for case in ["rebind-silence", "rebind-device"] {
        let outcome = handle_method(
            &live.h.engine,
            &HandshakeConfig::default(),
            true,
            "switch-audio",
            Some(fixture(&format!("switch-audio.{case}-params.json"))),
        )
        .await
        .unwrap();
        let Dispatch::Reply(result) = outcome else {
            panic!("{case}: expected a reply");
        };
        assert_eq!(
            result,
            fixture(&format!("switch-audio.{case}-result.json")),
            "{case}"
        );
    }
    assert_eq!(live.bound("source").await, "hw:CARD=USB");
    assert_eq!(live.h.engine.inner.lock().state, StreamState::Streaming);
}
