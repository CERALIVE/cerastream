use std::time::{Duration, Instant};

use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::{AudioMixUpdate, ChangeConfigParams, SetAudioMixParams};
use gstreamer::prelude::*;
use serde_json::{json, Value};

use super::{engine, harness::*, params};

#[path = "live_harness.rs"]
mod live_harness;
use live_harness::Live;

#[path = "rebind.rs"]
mod rebind;

#[path = "rebind_boundary.rs"]
mod rebind_boundary;

#[path = "rebind_stop_eos.rs"]
mod rebind_stop_eos;

#[path = "rebind_guards.rs"]
mod rebind_guards;

#[path = "meter_identity.rs"]
mod meter_identity;

#[path = "rebind_injection.rs"]
mod rebind_injection;

#[path = "rebind_transaction.rs"]
mod rebind_transaction;

#[path = "rebind_saved.rs"]
mod rebind_saved;

fn two_inputs() -> Value {
    json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1]},
        {"input_id": "hw:CARD=B", "tracks": [1], "delay_ms": 300}
    ]})
}

#[tokio::test]
async fn audio_mix_live_gain_moves_the_tone_level_without_rebuilding() {
    let mut live = Live::new(two_inputs());
    let before = live.level("a_in_level_0", |l| l.rms_db[0] > -30.0).rms_db[0];
    let applied = live
        .update(json!([{"input_id": "hw:CARD=A", "gain_db": -20.0}]))
        .await;
    assert_eq!(applied.inputs[0].gain_db, -20.0);
    let after = live.level("a_in_level_0", |l| {
        (l.rms_db[0] - before + 20.0).abs() < 2.0
    });
    eprintln!(
        "audio_mix_live gain before={before:.2} after={:.2}dBFS",
        after.rms_db[0]
    );
    assert!(after.peak_db.iter().all(|db| *db < -30.0));
    let event = live.event(|event| {
        matches!(event, Event::AudioLevel { inputs, .. }
        if inputs.len() == 2 && (inputs[0].rms_db[0] - before + 20.0).abs() < 2.0)
    });
    eprintln!("audio_mix_live gain audio-level={event:?}");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_live_mute_silences_only_that_input_and_its_meter() {
    let mut live = Live::new(two_inputs());
    live.level("a_in_level_1", |l| l.rms_db[0] > -30.0);
    let applied = live
        .update(json!([{"input_id": "hw:CARD=B", "mute": true}]))
        .await;
    // What this input had taken by now still plays for its 300 ms delay, and nothing after it.
    let silent_from = live.h.running_ns().div_ceil(1_000_000) + 300;
    assert!(applied.inputs[0].mute);
    let muted = live.level("a_in_level_1", |l| {
        l.rms_db.iter().chain(&l.peak_db).all(|db| *db < -70.0)
    });
    live.level("a_in_level_0", |l| l.rms_db.iter().all(|db| *db > -30.0));
    let event = live.event(|event| {
        matches!(event, Event::AudioLevel { inputs, .. }
        if inputs.len() == 2 && inputs[1].rms_db.iter().all(|db| *db < -70.0))
    });
    let wire = serde_json::to_value(event).unwrap();
    assert_eq!(wire["inputs"][1]["rms_db"], json!(muted.rms_db));
    assert_eq!(wire["inputs"][1]["peak_db"], json!(muted.peak_db));
    let played = live.h.window(1, 0, silent_from + 1000);
    for second in played.as_chunks::<48_000>().0 {
        assert!(goertzel(second, 400.0) > -30.0);
    }
    let after = &played[usize::try_from(silent_from * 48).unwrap()..];
    assert!(goertzel(after, 400.0) > -30.0);
    absent(after, 1000.0, "the muted input");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_live_delay_increase_inserts_only_the_difference_on_that_input() {
    assert_delay_increase(2000, 2500).await;
}

#[tokio::test]
async fn audio_mix_live_delay_early_increase_inserts_only_the_difference() {
    assert_delay_increase(500, 1000).await;
}

async fn assert_delay_increase(from_ms: u64, to_ms: u64) {
    let live = Live::new(two_inputs());
    let before = live.h.window(1, from_ms, to_ms);
    assert!(goertzel(&before, 1000.0) > -30.0);
    let applied = live
        .update(json!([{"input_id": "hw:CARD=B", "delay_ms": 800}]))
        .await;
    assert_eq!(applied.inputs[0].delay_ms, 800);
    let deadline = Instant::now() + Duration::from_secs(3);
    let samples = live.h.next_second(1, deadline);
    let mut samples = [samples, live.h.next_second(1, deadline)].concat();
    // Exact 20 ms windows reject the 1000 Hz tone while retaining the 400 Hz input.
    let windows = samples.as_chunks_mut::<960>().0;
    let mut silence = None;
    let mut returned = None;
    for (index, window) in windows.iter().enumerate() {
        assert!(
            goertzel(window, 400.0) > -30.0,
            "unaffected input dropped at {index}"
        );
        let audible = goertzel(window, 1000.0) > -30.0;
        if !audible && silence.is_none() {
            silence = Some(index);
        } else if audible && silence.is_some() {
            returned = Some(index);
            break;
        }
    }
    let silence = silence.expect("delay inserts silence");
    assert!(
        silence * 20 <= 350,
        "change exceeded the previous 300 ms delay"
    );
    let gap_ms = (returned.expect("delayed tone returns") - silence) * 20;
    eprintln!("audio_mix_live delay 300 -> 800 gap={gap_ms}ms");
    assert!((450..=550).contains(&gap_ms), "{gap_ms}ms");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_live_delay_decrease_drops_only_the_difference_without_silence() {
    let mut audio = two_inputs();
    audio["inputs"][1]["delay_ms"] = json!(800);
    let live = Live::new(audio);
    // Encode source time in PCM so skipped audio is observable after the mixer.
    live.h
        .pipeline
        .by_name("a_in_vol_1")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gstreamer::PadProbeType::BUFFER, |_, info| {
            if let Some(gstreamer::PadProbeData::Buffer(ref mut buffer)) = info.data {
                let buffer = buffer.make_mut();
                let marker = i16::try_from(buffer.pts().unwrap().mseconds() * 4).unwrap();
                let mut map = buffer.map_writable().unwrap();
                for sample in map.as_mut_slice().as_chunks_mut::<2>().0 {
                    sample.copy_from_slice(&marker.to_le_bytes());
                }
            }
            gstreamer::PadProbeReturn::Ok
        });
    let before = live.h.window(1, 2500, 3000);
    let mean_source_ms = |samples: &[f64]| {
        samples.iter().sum::<f64>() * 8192.0 / f64::from(u32::try_from(samples.len()).unwrap())
    };
    let old_origin = mean_source_ms(&before) - 2750.0;
    let applied = live
        .update(json!([{"input_id": "hw:CARD=B", "delay_ms": 300}]))
        .await;
    assert_eq!(applied.inputs[0].delay_ms, 300);
    let after = live.h.window(1, 3000, 4500);
    let mut first_new_delay = None;
    for (index, window) in after.as_chunks::<2400>().0.iter().enumerate() {
        assert!(goertzel(window, 400.0) > -30.0, "unaffected input dropped");
        assert!(mean_source_ms(window) > 1000.0, "delayed input fell silent");
        let output_ms = 3025.0 + f64::from(u32::try_from(index).unwrap()) * 50.0;
        if (mean_source_ms(window) - output_ms - old_origin - 500.0).abs() < 50.0 {
            first_new_delay.get_or_insert(index * 50);
        }
    }
    assert!(first_new_delay.expect("new delay reaches the mix") <= 850);
    let new_origin = mean_source_ms(&after[48_000..]) - 4250.0;
    let dropped_ms = new_origin - old_origin;
    eprintln!("audio_mix_live delay 800 -> 300 dropped={dropped_ms:.2}ms");
    assert!((450.0..=550.0).contains(&dropped_ms), "{dropped_ms}ms");
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_live_applied_values_survive_reconnect_and_rebuild() {
    let live = Live::new(two_inputs());
    let applied = live
        .update(json!([
            {"input_id": "hw:CARD=A", "gain_db": -20.0, "delay_ms": 120},
            {"input_id": "hw:CARD=B", "mute": true}
        ]))
        .await;
    assert_eq!(
        serde_json::to_value(&applied).unwrap(),
        json!({"inputs": [
            {"input_id": "hw:CARD=A", "gain_db": -20.0, "mute": false, "delay_ms": 120},
            {"input_id": "hw:CARD=B", "gain_db": 0.0, "mute": true, "delay_ms": 300}
        ]})
    );
    live.same_pipeline();
    let (current, intended) = {
        let inner = live.h.engine.inner.lock();
        (
            inner.current_params.clone().unwrap(),
            inner.intent.intended.clone().unwrap(),
        )
    };
    let rebuilt_params = super::super::change_policy::merge_delta(
        &current,
        &ChangeConfigParams {
            resolution: Some("1280x720".into()),
            ..Default::default()
        },
    );
    let reconnect_params = super::super::intent::project(&intended, None, None);
    for saved in [rebuilt_params, reconnect_params] {
        let h = Harness::new(serde_json::to_value(saved.audio.unwrap()).unwrap());
        h.play();
        let samples = h.window(1, 500, 1500);
        let gain = goertzel(&samples, 400.0);
        assert!((gain + 32.0).abs() < 2.0, "retained gain={gain}");
        assert!(goertzel(&samples, 1000.0) < -70.0, "retained mute");
        assert_eq!(
            h.pipeline
                .by_name("a_in_delay_0")
                .unwrap()
                .static_pad("src")
                .unwrap()
                .offset(),
            120_000_000,
            "reconnect and rebuild retain the applied input delay"
        );
    }
}

#[tokio::test]
async fn audio_mix_live_events_keep_track_one_and_each_input_distinct() {
    let audio = json!({"inputs": [
        {"input_id": "hw:CARD=A", "tracks": [1], "gain_db": -20.0},
        {"input_id": "hw:CARD=B", "tracks": [2]}
    ]});
    let mut live = Live::on(Harness::first_leg_on_time(audio.clone()), audio);
    let event = live.event(|event| {
        matches!(event, Event::AudioLevel { inputs, .. }
        if inputs.len() == 2)
    });
    let Event::AudioLevel {
        inputs,
        rms_db,
        peak_db,
        channels,
        source,
        ..
    } = event
    else {
        panic!("expected audio-level");
    };
    assert_eq!(channels, Some(2));
    assert_eq!(
        source.unwrap().owner,
        cerastream_ipc::events::MeterOwner::Streaming
    );
    assert_eq!(
        inputs
            .iter()
            .map(|i| i.input_id.as_str())
            .collect::<Vec<_>>(),
        ["hw:CARD=A", "hw:CARD=B"]
    );
    for input in &inputs {
        assert_eq!(input.channels, 2);
        assert_eq!(input.rms_db.len(), 2);
        assert_eq!(input.peak_db.len(), 2);
    }
    let rms = rms_db.unwrap();
    for channel in 0..2 {
        assert!((inputs[0].rms_db[channel] + 35.05).abs() < 2.0);
        assert!((inputs[1].rms_db[channel] + 15.05).abs() < 2.0);
        assert!(
            (rms[channel] - inputs[0].rms_db[channel]).abs() < 1.0,
            "top-level meter must remain Track 1, got {rms:?}"
        );
        assert!((peak_db.as_ref().unwrap()[channel] - inputs[0].peak_db[channel]).abs() < 1.0);
    }
    eprintln!("audio_mix_live per-input levels={inputs:?}, Track 1={rms:?}");
}

#[tokio::test]
async fn audio_mix_live_unknown_input_returns_device_not_found_without_writes() {
    let live = Live::new(two_inputs());
    let before = live.h.engine.inner.lock().current_params.clone();
    let error = live
        .h
        .engine
        .set_audio_mix(
            serde_json::from_value(json!({"inputs": [
                {"input_id": "hw:CARD=A", "mute": true},
                {"input_id": "missing", "gain_db": -20.0}
            ]}))
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::AudioDeviceNotFound(id) if id == "missing"));
    assert!(!live
        .h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .property::<bool>("mute"));
    assert_eq!(live.h.engine.inner.lock().current_params, before);
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_live_inactive_rejects_idle_and_legacy_sessions() {
    let engine = engine();
    for active in [false, true] {
        if active {
            let mut inner = engine.inner.lock();
            inner.session = Some(super::super::Session::fake(std::sync::Arc::new(
                NullTransport,
            )));
            inner.current_params = Some(params(json!({"codec": "opus"})));
        }
        let error = engine
            .set_audio_mix(
                serde_json::from_value(json!({"inputs": [
                    {"input_id": "hw:CARD=A", "mute": true}
                ]}))
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EngineError::ParamsInvalid(message)
            if message.split(':').next() == Some("audio-mix-inactive")));
    }
}

#[tokio::test]
async fn audio_mix_live_invalid_ranges_reject_the_entire_update() {
    let live = Live::new(two_inputs());
    let before = live.h.engine.inner.lock().current_params.clone();
    let mut bad = AudioMixUpdate {
        input_id: "hw:CARD=B".into(),
        gain_db: None,
        mute: None,
        delay_ms: None,
    };
    for gain in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -60.1, 12.1] {
        bad.gain_db = Some(gain);
        let error = live
            .h
            .engine
            .set_audio_mix(SetAudioMixParams {
                inputs: vec![
                    AudioMixUpdate {
                        input_id: "hw:CARD=A".into(),
                        gain_db: None,
                        mute: Some(true),
                        delay_ms: None,
                    },
                    bad.clone(),
                ],
            })
            .await
            .unwrap_err();
        assert!(matches!(error, EngineError::ParamsInvalid(message)
            if message.split(':').next() == Some("audio-gain-range")));
    }
    bad.gain_db = None;
    bad.delay_ms = Some(2001);
    let error = live
        .h
        .engine
        .set_audio_mix(SetAudioMixParams { inputs: vec![bad] })
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::ParamsInvalid(message)
        if message.split(':').next() == Some("audio-delay-range")));
    assert!(!live
        .h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .property::<bool>("mute"));
    assert_eq!(live.h.engine.inner.lock().current_params, before);
    live.same_pipeline();
}
