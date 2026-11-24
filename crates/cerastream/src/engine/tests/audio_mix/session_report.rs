//! Each start reports its session sequence and effective audio launch.
use std::sync::Arc;

use cerastream_core::config::{AudioBackend, Config};
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::{AudioLaunch, SessionAudio, StartParams};
use serde_json::{json, Value};
use tokio::sync::broadcast::Receiver;

use super::super::capture_resilience::StartOrigin;
use super::harness::{NullTransport, PipelineStop};
use super::{engine, params, Engine};

fn engine_and_events() -> (Arc<Engine>, Receiver<Arc<EventEnvelope>>) {
    gstreamer::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let bus = cerastream_ipc::EventBus::new();
    let events = bus.subscribe();
    engine.set_bus(bus);
    (engine, events)
}

/// The real session build and launch, with a transport that needs no receiver.
fn start_on(engine: &Arc<Engine>, audio: Value) -> StartParams {
    let start = params(audio);
    let owner = Arc::downgrade(engine);
    let build = start.clone();
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let mut session = engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::new(NullTransport);
        Ok(session)
    }));
    start
}

fn streaming_status(events: &mut Receiver<Arc<EventEnvelope>>) -> SessionAudio {
    while let Ok(envelope) = events.try_recv() {
        if let Event::Status {
            active_encode: Some(_),
            session_audio,
            ..
        } = &envelope.params
        {
            return session_audio.clone();
        }
    }
    panic!("start published no streaming status");
}

fn assert_inactive(result: Result<impl std::fmt::Debug, EngineError>) {
    assert!(
        matches!(&result, Err(EngineError::ParamsInvalid(message))
            if message.split(':').next() == Some("audio-mix-inactive")),
        "{result:?}"
    );
}

fn silent_mix() -> Value {
    json!({"codec": "opus", "inputs": [
        {"input_id": "silent-source", "silent": true, "tracks": [1]}
    ]})
}

#[tokio::test]
async fn audio_launch_and_session_seq_reach_the_start_result_and_status() {
    for (audio, launch) in [
        (json!({"mode": "none"}), AudioLaunch::None),
        (json!({"codec": "opus"}), AudioLaunch::Silence),
        (silent_mix(), AudioLaunch::Mix),
    ] {
        let (engine, mut events) = engine_and_events();
        let result = engine.start(start_on(&engine, audio)).await.unwrap();
        let reported = &result.session_audio;
        assert_eq!(reported.audio_launch, Some(launch), "{launch:?}");
        assert!(reported.session_seq.is_some(), "{launch:?}");
        assert_eq!(
            (&reported.audio_device, reported.audio_silenced),
            (&None, None)
        );
        assert_eq!(&streaming_status(&mut events), reported, "{launch:?}");
        engine.stop(None).await.unwrap();
    }
}

#[tokio::test]
async fn get_audio_mix_reads_the_running_mix_of_this_session_only() {
    let (engine, _events) = engine_and_events();
    assert_inactive(engine.get_audio_mix().await);
    let first = engine.start(start_on(&engine, silent_mix())).await.unwrap();
    let seq = first.session_audio.session_seq.unwrap();
    engine
        .set_audio_mix(
            serde_json::from_value(json!({"inputs": [
                {"input_id": "silent-source", "gain_db": -6.0, "mute": true}
            ]}))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(engine.get_audio_mix().await.unwrap()).unwrap(),
        json!({"session_seq": seq, "inputs": [{
            "input_id": "silent-source", "gain_db": -6.0, "mute": true, "delay_ms": 0,
            "bound_device": "silence", "tracks": [1]
        }]})
    );
    engine.stop(None).await.unwrap();
    assert_inactive(engine.get_audio_mix().await);
    let second = engine
        .start(start_on(&engine, json!({"mode": "none"})))
        .await
        .unwrap();
    assert_ne!(second.session_audio.session_seq, Some(seq));
    assert_inactive(engine.get_audio_mix().await);
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn a_late_network_codec_status_carries_the_running_session_audio() {
    use super::super::probe::NetworkCodecCell;
    let (engine, mut events) = engine_and_events();
    let slot = Arc::new(parking_lot::Mutex::new(None));
    let start = params(silent_mix());
    let (owner, build, codec) = (Arc::downgrade(&engine), start.clone(), Arc::clone(&slot));
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let mut session = engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::new(NullTransport);
        session.input_codec = Arc::clone(&codec);
        Ok(session)
    }));
    let cell = NetworkCodecCell::new(
        Arc::clone(&slot),
        Some(engine.bus.get().unwrap().clone()),
        Some("rtmp".into()),
        "rtmp".into(),
        cerastream_ipc::events::ActiveEncode::new("h264".into(), "640x480".into(), 30.0),
        None,
    )
    .for_engine(&engine);
    let result = engine.start(start).await.unwrap();
    assert_eq!(streaming_status(&mut events), result.session_audio);
    cell.resolve("h264".into());
    let late = streaming_status(&mut events);
    assert_eq!(
        late, result.session_audio,
        "a late status reports the same session"
    );
    assert_eq!(late.audio_launch, Some(AudioLaunch::Mix));
    assert!(late.session_seq.is_some());
    engine.stop(None).await.unwrap();
}

#[test]
fn network_sources_and_mixes_classify_their_audio_launch() {
    let engine = engine();
    for (pipeline, audio, launch, device, silenced) in [
        (
            "rtmp",
            json!({"codec": "opus"}),
            AudioLaunch::Single,
            Some("embedded"),
            Some(false),
        ),
        (
            "srt",
            json!({"codec": "opus", "inputs": [
                {"input_id": "source", "device": "embedded", "tracks": [1]}
            ]}),
            AudioLaunch::Mix,
            None,
            None,
        ),
    ] {
        let mut start = params(audio);
        start.pipeline = pipeline.into();
        let session = engine.build_session(&start).unwrap();
        let _stop = PipelineStop(session.pipeline.clone());
        let report = session.audio_report();
        assert_eq!(
            (
                report.audio_launch,
                report.audio_device.as_deref(),
                report.audio_silenced
            ),
            (Some(launch), device, silenced),
            "{pipeline}"
        );
    }
}

#[tokio::test]
async fn a_single_device_session_reports_its_fixed_device_and_the_selected_leg() {
    let engine = engine();
    let start = params(json!({"codec": "opus", "device": "hw:CARD=A"}));
    // No ALSA card here: an internal start runs the device leg on its silence placeholder.
    let session = engine
        .build_session_with_origin(&start, AudioBackend::Alsa, StartOrigin::Internal)
        .unwrap();
    let _stop = PipelineStop(session.pipeline.clone());
    let report = |engine: &Engine| {
        let inner = engine.inner.lock();
        let report = inner.session.as_ref().unwrap().audio_report();
        (
            report.audio_launch,
            report.audio_device,
            report.audio_silenced,
        )
    };
    engine.inner.lock().session = Some(session);
    let device = Some("hw:CARD=A".to_string());
    assert_eq!(
        report(&engine),
        (Some(AudioLaunch::Single), device.clone(), Some(true))
    );
    for (target, silenced) in [
        ("hw:CARD=A", false),
        ("silence", true),
        ("hw:CARD=A", false),
    ] {
        engine
            .switch_audio(serde_json::from_value(json!({"audio_input_id": target})).unwrap())
            .await
            .unwrap();
        assert_eq!(
            report(&engine),
            (Some(AudioLaunch::Single), device.clone(), Some(silenced)),
            "{target}"
        );
    }
    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        session.teardown();
    }
}
