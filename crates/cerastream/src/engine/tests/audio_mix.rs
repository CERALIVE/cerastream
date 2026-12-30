//! Program audio mix admission is checked before any pipeline is opened.
use cerastream_core::config::Config;
use cerastream_core::sources::{DiscoveredDevice, NullSink, PipeWireNodeIdentity};
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{StartParams, StreamState};
use gstreamer::prelude::*;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::Engine;

#[path = "audio_mix/harness.rs"]
pub(in crate::engine) mod harness;
use harness::*;

#[path = "audio_mix/live.rs"]
mod live;

#[path = "audio_mix/recovery.rs"]
mod recovery;

#[path = "audio_mix/session_report.rs"]
mod session_report;

/// A card both backends can open: by its ALSA id, or by its PipeWire node.
fn card(id: &str) -> DiscoveredDevice {
    DiscoveredDevice::audio(id, &format!("hw:CARD={id}"))
        .with_alsa_card_id(id)
        .with_pipewire_node(PipeWireNodeIdentity {
            node_name: Some(format!("node-{id}")),
            alsa_card_id: Some(id.into()),
            ..PipeWireNodeIdentity::default()
        })
}

fn engine() -> Engine {
    engine_with(|id| DiscoveredDevice::audio(id, &format!("hw:CARD={id}")).with_alsa_card_id(id))
}

fn engine_with(card: impl Fn(&str) -> DiscoveredDevice) -> Engine {
    gstreamer::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let mut registry =
        cerastream_core::sources::DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for id in ["A", "B", "C", "D", "E", "USB"] {
        registry.observe_added(card(id), now);
    }
    registry.flush(now);
    *engine.device_registry.lock().unwrap() = registry;
    engine
}

fn params(audio: Value) -> StartParams {
    serde_json::from_value(json!({
        "pipeline": "test",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "fixed"},
        "audio": audio
    }))
    .unwrap()
}

#[tokio::test]
async fn audio_mix_validation_rejects_each_invalid_contract_before_building() {
    let a = json!({"input_id": "hw:CARD=A", "tracks": [1]});
    let too_many = ["A", "B", "C", "D", "E"]
        .map(|id| json!({"input_id": format!("hw:CARD={id}"), "tracks": [1]}));
    let cases = [
        (json!({"inputs": []}), "audio-mix-empty"),
        (json!({"inputs": too_many}), "audio-mix-too-many-inputs"),
        (
            json!({"inputs": [a.clone(), a.clone()]}),
            "audio-mix-duplicate-input",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": []}]}),
            "audio-tracks-invalid",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [0]}]}),
            "audio-tracks-invalid",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [5]}]}),
            "audio-tracks-invalid",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1, 1]}]}),
            "audio-tracks-invalid",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [2]}]}),
            "audio-tracks-gap",
        ),
        (
            json!({"inputs": [a.clone(), {"input_id": "hw:CARD=B", "tracks": [3]}]}),
            "audio-tracks-gap",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1], "gain_db": -60.1}]}),
            "audio-gain-range",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1], "gain_db": 12.1}]}),
            "audio-gain-range",
        ),
        (
            json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1], "delay_ms": 2001}]}),
            "audio-delay-range",
        ),
        (
            json!({"inputs": [a.clone()], "device": "hw:CARD=A"}),
            "audio-mix-with-device",
        ),
        (
            json!({"inputs": [a], "mode": "none"}),
            "audio-mix-with-mode-none",
        ),
        (
            json!({"inputs": [{"input_id": "embedded", "tracks": [1]}]}),
            "audio-mix-embedded-without-network-source",
        ),
        (
            json!({"inputs": [{"input_id": "source", "device": "embedded", "tracks": [1]}]}),
            "audio-mix-embedded-without-network-source",
        ),
        (
            json!({"inputs": [
                {"input_id": "silent-source", "silent": true, "device": "hw:CARD=A", "tracks": [1]}
            ]}),
            "audio-mix-silent-with-device",
        ),
    ];
    for (audio, token) in cases {
        let engine = engine();
        let error = engine.start(params(audio)).await.unwrap_err();
        let EngineError::ParamsInvalid(message) = error else {
            panic!("{token}: {error:?}");
        };
        assert_eq!(message.split(':').next().unwrap(), token);
        assert_eq!(engine.inner.lock().state, StreamState::Idle);
        assert!(engine.inner.lock().session.is_none());
    }
}

#[tokio::test]
async fn audio_mix_unknown_input_keeps_existing_device_not_found_error() {
    let engine = engine();
    let error = engine
        .start(params(json!({
            "inputs": [{"input_id": "missing", "tracks": [1]}]
        })))
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::AudioDeviceNotFound(id) if id == "missing"));
    assert!(engine.inner.lock().session.is_none());
}

#[test]
fn audio_mix_available_plugins_advertise_the_contract() {
    let caps = engine().capabilities_impl().unwrap();
    let mix = caps
        .audio_mix
        .expect("installed mixer and volume enable audio mix");
    assert_eq!(mix.max_inputs, 4);
    assert_eq!(mix.max_tracks, 4);
    assert_eq!(mix.gain_db_min, -60.0);
    assert_eq!(mix.gain_db_max, 12.0);
    assert_eq!(mix.delay_ms_max, 2000);
    let features = caps.features.unwrap();
    assert!(features.contains(&"audio-mix".into()));
    assert!(features.contains(&"audio-mix-source-follow".into()));
}

#[test]
fn audio_mix_two_tones_share_track_one() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    h.play();
    let samples = h.window(1, 200, 1200);
    for tone in [400.0, 1000.0] {
        let db = goertzel(&samples, tone);
        eprintln!("audio_mix Track 1 {tone}Hz={db:.2}dBFS");
        assert!(db > -30.0, "{tone}Hz={db}");
    }
    h.finish_capture().assert_streams_and_av_origin(1);
}

#[test]
fn audio_mix_muted_input_is_inaudible_after_its_volume() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1], "mute": true}
    ]}));
    h.play();
    let samples = h.window(1, 200, 1200);
    assert!(goertzel(&samples, 400.0) > -30.0);
    let db = goertzel(&samples, 1000.0);
    eprintln!("audio_mix muted 1000Hz={db:.2}dBFS");
    assert!(db < -70.0, "{db}");
}

#[test]
fn audio_mix_minus_twenty_db_reduces_that_tone_by_twenty_db() {
    let measure = |gain| {
        let h = Harness::new(json!({"inputs": [
            {"input_id": "hw:CARD=A", "tracks": [1], "gain_db": gain},
            {"input_id": "hw:CARD=B", "tracks": [1]}
        ]}));
        h.play();
        let samples = h.window(1, 200, 1200);
        assert!(goertzel(&samples, 1000.0) > -30.0);
        goertzel(&samples, 400.0)
    };
    let difference = measure(-20.0) - measure(0.0);
    eprintln!("audio_mix gain delta={difference:.2}dB");
    assert!((difference + 20.0).abs() <= 2.0, "{difference}");
}

#[test]
fn audio_mix_two_muxed_tracks_are_isolated_and_keep_av_origin() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]}));
    h.play();
    let one = h.window(1, 200, 1200);
    let two = h.window(2, 200, 1200);
    assert!(goertzel(&one, 400.0) > -30.0);
    assert!(goertzel(&one, 1000.0) < -70.0);
    assert!(goertzel(&two, 1000.0) > -30.0);
    assert!(goertzel(&two, 400.0) < -70.0);
    let capture = h.finish_capture();
    capture.assert_streams_and_av_origin(2);
    let decoded = capture.decode_track(0);
    assert!(goertzel(&decoded, 400.0) > -30.0);
    assert!(goertzel(&decoded, 1000.0) < -60.0);
}

#[test]
fn audio_mix_one_input_can_feed_both_muxed_tracks() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1, 2]}
    ]}));
    h.play();
    for track in [1, 2] {
        assert!(goertzel(&h.window(track, 200, 1200), 400.0) > -30.0);
    }
    let capture = h.finish_capture();
    capture.assert_streams_and_av_origin(2);
    for track in [0, 1] {
        assert!(goertzel(&capture.decode_track(track), 400.0) > -30.0);
    }
}

#[test]
fn audio_mix_delayed_input_starts_at_three_hundred_ms() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1], "delay_ms": 300}
    ]}));
    h.play();
    let samples = h.window(1, 0, 1000);
    assert!(goertzel(&samples[..2400], 400.0) > -30.0);
    let onset = samples
        .as_chunks::<960>()
        .0
        .iter()
        .position(|window| goertzel(window, 1000.0) > -30.0)
        .expect("delayed tone arrives")
        * 20;
    eprintln!("audio_mix delayed 1000Hz onset={onset}ms");
    assert!((270..=330).contains(&onset), "{onset}ms");
}

#[test]
fn audio_mix_global_delay_reaches_every_track() {
    let h = Harness::new(json!({"delay_ms": -120, "inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1, 2]}
    ]}));
    for name in ["a_delay", "a_delay_2"] {
        assert_eq!(
            h.pipeline
                .by_name(name)
                .unwrap()
                .static_pad("src")
                .unwrap()
                .offset(),
            -120_000_000
        );
    }
    for (delay, expected) in [(800, 800_000_000), (0, 0)] {
        super::encode::set_audio_delay_signed(&h.pipeline, delay).unwrap();
        for name in ["a_delay", "a_delay_2"] {
            assert_eq!(
                h.pipeline
                    .by_name(name)
                    .unwrap()
                    .static_pad("src")
                    .unwrap()
                    .offset(),
                expected
            );
        }
    }
    super::encode::set_audio_delay_signed(&h.pipeline, -120).unwrap();
    for name in ["a_delay", "a_delay_2"] {
        assert_eq!(
            h.pipeline
                .by_name(name)
                .unwrap()
                .static_pad("src")
                .unwrap()
                .offset(),
            -120_000_000
        );
    }
}

#[test]
fn audio_mix_device_two_loss_keeps_device_one_audible() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    h.play();
    assert!(goertzel(&h.window(1, 200, 1200), 1000.0) > -30.0);
    let second_switch = h.capture_switch(1);
    assert!(!second_switch.property::<bool>("auto-switch"));
    assert_eq!(
        second_switch
            .property::<gstreamer::Pad>("active-pad")
            .property::<u32>("priority"),
        0
    );
    let (selected_silence, silence_selected) = std::sync::mpsc::channel();
    let notify = second_switch.connect_notify(Some("active-pad"), move |switch, _| {
        if switch
            .property::<Option<gstreamer::Pad>>("active-pad")
            .is_some_and(|pad| pad.property::<u32>("priority") == 1)
        {
            let _ = selected_silence.send(());
        }
    });
    let _actuator = h.actuator();
    let now = Instant::now();
    let registry_handle = h.engine.device_registry();
    let mut registry = registry_handle.lock().unwrap();
    registry.observe_removed("hw:CARD=B", now);
    registry.flush(now);
    drop(registry);
    h.stop_source("B");
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let samples = h.next_second(1, deadline);
        assert!(goertzel(&samples, 400.0) > -30.0, "unaffected input lost");
        if goertzel(&samples, 1000.0) < -70.0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "lost input did not become silence"
        );
    }
    silence_selected
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .expect("input 2 actuator must select its silence pad after device loss");
    second_switch.disconnect(notify);
    assert_eq!(
        second_switch
            .property::<gstreamer::Pad>("active-pad")
            .property::<u32>("priority"),
        1
    );
    eprintln!("audio_mix input 2 actuator selected its silence pad");
}

/// The mixer writes the silence of a lost input itself, also when no other input is left.
#[test]
fn audio_mix_that_loses_its_only_microphone_leaves_no_hole() {
    let h = Harness::new(json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1]}]}));
    let encoder = h.encoder_input(1);
    h.play();
    assert!(goertzel(&h.window(1, 200, 1200), 400.0) > -30.0);
    let _actuator = h.actuator();
    let now = Instant::now();
    {
        let registry = h.engine.device_registry();
        let mut registry = registry.lock().unwrap();
        registry.observe_removed("hw:CARD=A", now);
        registry.flush(now);
    }
    h.stop_source("A");
    let lost = h.running_ns();
    let mut end = None;
    loop {
        let next = encoder.recv_timeout(Duration::from_secs(5)).unwrap();
        if let Some(end) = end {
            assert!(
                next.start_ns.abs_diff(end) <= 25_000,
                "a hole or an overlap"
            );
        }
        let length = next.samples.len() as u64 * 1_000_000_000 / 48_000;
        end = Some(next.start_ns + length);
        if next.start_ns > lost + 2_000_000_000 {
            assert!(next.samples.iter().all(|sample| *sample == 0.0));
            break;
        }
    }
}

#[test]
fn audio_mix_embedded_pad_becomes_audible_after_arrival() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "embedded", "tracks": [1]}
    ]}));
    h.play();
    assert!(goertzel(&h.window(1, 0, 200), 1000.0) < -70.0);
    h.attach_embedded_tone();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if goertzel(&h.next_second(1, deadline), 1000.0) > -30.0 {
            break;
        }
        assert!(Instant::now() < deadline, "embedded input stayed silent");
    }
}

#[test]
fn audio_mix_absent_inputs_keep_the_legacy_graph() {
    let engine = engine();
    let session = engine
        .build_session(&params(json!({"codec": "opus"})))
        .unwrap();
    let _stop = PipelineStop(session.pipeline.clone());
    for element in session.pipeline.iterate_recurse().into_iter() {
        let element = element.unwrap();
        assert!(!element.name().starts_with("a_mix_"));
        assert!(!element.name().starts_with("a_in_"));
        assert_ne!(element.factory().unwrap().name(), "audiomixer");
    }
}

#[tokio::test]
async fn audio_mix_switch_audio_refuses_a_running_mix() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]}
    ]}));
    let mut session = super::Session::fake(Arc::new(NullTransport));
    session.pipeline = h.pipeline.clone();
    session.audio_mix = Some(h.mix.clone());
    h.engine.inner.lock().session = Some(session);
    let error = h
        .engine
        .switch_audio(
            serde_json::from_value(json!({
                "audio_input_id": "hw:CARD=A"
            }))
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::ParamsInvalid(message) if
        message.split(':').next() == Some("audio-mix-active")));
}

#[test]
fn audio_mix_capability_requires_both_factories() {
    for (mixer, volume) in [(false, false), (true, false), (false, true), (true, true)] {
        let ready = super::audio_mix::available_with(|name| match name {
            "audiomixer" => mixer,
            "volume" => volume,
            _ => panic!("unexpected factory"),
        });
        let caps = engine()
            .capabilities_impl_with_audio_mix(false, None, ready)
            .unwrap();
        assert_eq!(caps.audio_mix.is_some(), mixer && volume);
        let features = caps.features.unwrap();
        assert!(features
            .contains(&cerastream_ipc::constants::AUDIO_IDLE_INPUT_METERS_FEATURE.to_owned()));
        assert_eq!(features.contains(&"audio-mix".into()), mixer && volume);
        assert_eq!(
            features.contains(&"audio-mix-source-follow".into()),
            mixer && volume
        );
    }
}

#[test]
fn audio_mix_production_network_session_keeps_embedded_audio_in_the_mix() {
    let engine = engine();
    let mut start = params(json!({"codec": "opus", "inputs": [
        {"input_id": "embedded", "tracks": [1, 2]}
    ]}));
    start.pipeline = "srt".into();
    let session = engine.build_session(&start).unwrap();
    let _stop = PipelineStop(session.pipeline.clone());
    assert!(session.audio.is_none());
    assert!(session.audio_mix.is_some());
    for name in [
        "a_mix_1",
        "a_mix_2",
        "a_in_embedded_head",
        "program_level",
        "a_delay",
        "a_delay_2",
    ] {
        assert!(session.pipeline.by_name(name).is_some(), "{name}");
    }
    assert!(super::network::network_embedded_audio_enabled(
        &cerastream_core::sources::InputKind::SrtIngest { port: 9000 },
        start.audio.as_ref()
    ));
    start.audio.as_mut().unwrap().inputs.as_mut().unwrap()[0].input_id = "hw:CARD=A".into();
    assert!(!super::network::network_embedded_audio_enabled(
        &cerastream_core::sources::InputKind::SrtIngest { port: 9000 },
        start.audio.as_ref()
    ));
}

#[test]
fn audio_mix_four_tracks_carry_one_input_without_a_gap() {
    let h = Harness::new(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1, 2, 3, 4]}
    ]}));
    h.play();
    for track in 1..=4 {
        assert!(goertzel(&h.window(track, 200, 1200), 400.0) > -30.0);
    }
    h.finish_capture().assert_streams_and_av_origin(4);
}

/// Packets that start just before the end of the mixer's 10 ms arrive as it stops waiting
/// for them. The place never changes, so what one of them loses, all of them do.
#[test]
fn audio_mix_microphone_with_an_unlucky_start_loses_nothing() {
    let h = Harness::new(json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1]}]}));
    let mixer = h.pipeline.by_name("a_mix_1").unwrap();
    // Seven samples.
    mixer.static_pad("sink_0").unwrap().set_offset(-145_833);
    h.play();
    let samples = h.window(1, 400, 1400);
    assert!(goertzel(&samples, 400.0) > -30.0);
    // The tone repeats every 120 samples, and a missing piece does not.
    let broken = |step: &&[f64; 480]| (0..360).any(|at| (step[at] - step[at + 120]).abs() > 0.01);
    let broken = samples.as_chunks::<480>().0.iter().filter(broken).count();
    assert!(broken <= 10, "the tone breaks in {broken} of 100 steps");
}

#[test]
fn audio_mix_gain_rejects_nonfinite_values_and_accepts_exact_bounds() {
    let mut start = params(json!({"inputs": [{"input_id": "hw:CARD=A", "tracks": [1]}]}));
    for gain in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -60.0, 12.0] {
        start.audio.as_mut().unwrap().inputs.as_mut().unwrap()[0].gain_db = Some(gain);
        let result = super::audio_mix::validate(start.audio.as_ref(), false);
        if gain.is_finite() {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(EngineError::ParamsInvalid(message)) if
                message.split(':').next() == Some("audio-gain-range")));
        }
    }
}

#[test]
fn audio_mix_program_meter_leases_the_primary_input() {
    use super::audio_meter::mode::{meter_mode_for, MeterMode};
    let start = params(json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1]}
    ]}));
    assert_eq!(
        meter_mode_for(&start),
        MeterMode::Device("hw:CARD=A".into())
    );
    let mut embedded = params(json!({"inputs": [{"input_id": "embedded", "tracks": [1]}]}));
    embedded.pipeline = "srt".into();
    assert_eq!(meter_mode_for(&embedded), MeterMode::ProgramAudio);
}
