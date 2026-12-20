//! Each start reports its session sequence and effective audio launch.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cerastream_core::config::{AudioBackend, Config};
use cerastream_hal::HardwareKind;
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{Event, EventEnvelope};
use cerastream_ipc::messages::{AudioLaunch, SessionAudio, StartParams, StreamState};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use gstreamer as gst;
use gstreamer::prelude::*;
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
        let status = streaming_status(&mut events);
        assert_eq!(
            status.audio_launch,
            Some(launch),
            "{launch:?}: streaming status"
        );
        assert!(status.session_seq.is_some(), "{launch:?}: streaming status");
        let reported = &result.session_audio;
        assert_eq!(
            reported.audio_launch,
            Some(launch),
            "{launch:?}: Start result"
        );
        assert!(reported.session_seq.is_some(), "{launch:?}");
        assert_eq!(
            (&reported.audio_device, reported.audio_silenced),
            (&None, None)
        );
        assert_eq!(&status, reported, "{launch:?}");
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

/// Every streaming status published since the last look.
fn reports(events: &mut Receiver<Arc<EventEnvelope>>) -> Vec<(Option<String>, SessionAudio)> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match &envelope.params {
            Event::Status {
                active_encode: Some(encode),
                session_audio,
                ..
            } => Some((encode.input_codec.clone(), session_audio.clone())),
            _ => None,
        })
        .collect()
}

type Legs = Arc<parking_lot::Mutex<Vec<gst::Pipeline>>>;

/// A silent mix Start whose codec slot belongs to a production `network` leg, kept in
/// `legs`; `before_commit` sees the leg and the program once both graphs are built.
fn network_start(
    engine: &Arc<Engine>,
    network: &'static str,
    transport: Arc<dyn Transport>,
    legs: &Legs,
    before_commit: fn(&gst::Pipeline, &gst::Pipeline),
) -> StartParams {
    let start = params(silent_mix());
    let (owner, build, kept) = (Arc::downgrade(engine), start.clone(), Arc::clone(legs));
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let mut source = params(json!({"codec": "opus"}));
        source.pipeline = network.into();
        let leg = engine.build_session(&source)?;
        let mut session = engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::clone(&transport);
        session.input_codec = Arc::clone(&leg.input_codec);
        before_commit(&leg.pipeline, &session.pipeline);
        kept.lock().push(leg.pipeline);
        Ok(session)
    }));
    start
}

/// The leg's demuxer finds an H.264 stream.
fn announce(leg: &gst::Pipeline) {
    let caps = gst::Caps::builder("video/x-h264").build();
    let source = gst::ElementFactory::make("capsfilter")
        .property("caps", &caps)
        .build()
        .unwrap();
    let pad = source.static_pad("src").unwrap();
    let mut heard = false;
    // Taken first: the demuxer adds elements while it hears the stream.
    let elements: Vec<_> = leg
        .iterate_recurse()
        .into_iter()
        .map(Result::unwrap)
        .collect();
    for element in elements {
        let Some(factory) = element.factory() else {
            continue;
        };
        match factory.name().as_str() {
            "tsdemux" | "flvdemux" => {
                element.emit_by_name::<()>("pad-added", &[&pad]);
                heard = true;
            }
            _ => {}
        }
    }
    assert!(heard, "the production demuxer heard the stream");
}

#[tokio::test]
async fn a_retired_network_codec_callback_reports_nothing_after_stop() {
    let mut reported = Vec::new();
    for network in ["rtmp", "srt"] {
        let (engine, mut events) = engine_and_events();
        let legs = Legs::default();
        let start = network_start(&engine, network, Arc::new(NullTransport), &legs, |_, _| {});
        engine.start(start).await.unwrap();
        engine.stop(None).await.unwrap();
        reports(&mut events);
        announce(&legs.lock()[0]);
        reported.extend(reports(&mut events).into_iter().map(|late| (network, late)));
    }
    assert!(reported.is_empty(), "{reported:?}");
}

#[tokio::test]
async fn a_retired_network_codec_callback_reports_nothing_while_another_session_runs() {
    let (engine, mut events) = engine_and_events();
    let legs = Legs::default();
    for _ in 0..2 {
        let start = network_start(&engine, "srt", Arc::new(NullTransport), &legs, |_, _| {});
        engine.start(start).await.unwrap();
        if legs.lock().len() == 1 {
            engine.stop(None).await.unwrap();
        }
    }
    reports(&mut events);
    announce(&legs.lock()[0]);
    assert!(reports(&mut events).is_empty());
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn a_network_codec_callback_reports_nothing_once_stop_has_begun() {
    let (engine, mut events) = engine_and_events();
    let legs = Legs::default();
    let start = network_start(&engine, "srt", Arc::new(NullTransport), &legs, |_, _| {});
    engine.start(start).await.unwrap();
    reports(&mut events);
    engine.inner.lock().state = StreamState::Stopping;
    announce(&legs.lock()[0]);
    assert!(reports(&mut events).is_empty());
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn a_retired_network_codec_callback_reports_nothing_while_the_next_start_builds() {
    let (engine, mut events) = engine_and_events();
    let legs = Legs::default();
    let start = network_start(&engine, "srt", Arc::new(NullTransport), &legs, |_, _| {});
    engine.start(start).await.unwrap();
    engine.stop(None).await.unwrap();
    reports(&mut events);
    let (owner, next) = (Arc::downgrade(&engine), params(silent_mix()));
    let build = next.clone();
    engine.set_test_session_factory(Arc::new(move || {
        let engine = owner.upgrade().expect("engine owns its factory");
        let mut source = params(json!({"codec": "opus"}));
        source.pipeline = "srt".into();
        let leg = engine.build_session(&source)?;
        let mut session = engine.build_session_with_audio_backend(&build, AudioBackend::Alsa)?;
        session.transport = Arc::new(NullTransport);
        session.input_codec = Arc::clone(&leg.input_codec);
        announce(&legs.lock()[0]);
        Ok(session)
    }));
    let result = engine.start(next).await.unwrap();
    assert_eq!(reports(&mut events), [(None, result.session_audio)]);
    engine.stop(None).await.unwrap();
}

#[tokio::test]
async fn a_network_codec_callback_of_a_failed_start_reports_nothing() {
    struct Unreachable;
    impl Transport for Unreachable {
        fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
            Err(TransportError::Connect(-1))
        }
        fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
            Err(TransportError::Send(-1))
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            Ok(TransportStats::default())
        }
        fn stop(&self) {}
    }
    let mut reported = Vec::new();
    for network in ["rtmp", "srt"] {
        let (engine, mut events) = engine_and_events();
        let legs = Legs::default();
        let start = network_start(&engine, network, Arc::new(Unreachable), &legs, |_, _| {});
        engine.start(start).await.unwrap_err();
        reports(&mut events);
        announce(&legs.lock()[0]);
        reported.extend(reports(&mut events).into_iter().map(|late| (network, late)));
    }
    assert!(reported.is_empty(), "{reported:?}");
}

#[tokio::test]
async fn a_network_codec_callback_while_a_failed_start_unwinds_reports_nothing() {
    /// Its stop is the last step of the unwind.
    struct Unwinding(Legs, AtomicBool);
    impl Transport for Unwinding {
        fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
            Ok(())
        }
        fn send(&self, bytes: &[u8]) -> Result<usize, TransportError> {
            Ok(bytes.len())
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            Ok(TransportStats::default())
        }
        fn stop(&self) {
            announce(&self.0.lock()[0]);
            self.1.store(true, Ordering::Release);
        }
    }
    let mut reported = Vec::new();
    for network in ["rtmp", "srt"] {
        let (engine, mut events) = engine_and_events();
        let legs = Legs::default();
        let transport = Arc::new(Unwinding(Arc::clone(&legs), AtomicBool::new(false)));
        let start = network_start(&engine, network, transport.clone(), &legs, |_, program| {
            let absent = gst::ElementFactory::make("filesrc")
                .property("location", "/nonexistent/cerastream-test")
                .build()
                .unwrap();
            program.add(&absent).unwrap();
        });
        engine.start(start).await.unwrap_err();
        assert!(transport.1.load(Ordering::Acquire), "{network}: unwound");
        reported.extend(reports(&mut events).into_iter().map(|late| (network, late)));
    }
    assert!(reported.is_empty(), "{reported:?}");
}

#[tokio::test]
async fn a_network_codec_known_before_commit_reaches_start_and_status_with_the_session() {
    for network in ["rtmp", "srt"] {
        let (engine, mut events) = engine_and_events();
        let legs = Legs::default();
        let start = network_start(
            &engine,
            network,
            Arc::new(NullTransport),
            &legs,
            |leg, _| {
                announce(leg);
            },
        );
        let result = engine.start(start).await.unwrap();
        assert!(result.session_audio.session_seq.is_some(), "{network}");
        assert_eq!(result.session_audio.audio_launch, Some(AudioLaunch::Mix));
        let h264 = Some("h264".to_string());
        assert_eq!(
            reports(&mut events),
            [
                (h264.clone(), SessionAudio::default()),
                (h264, result.session_audio)
            ],
            "{network}: announced once while assembling, then by the commit"
        );
        announce(&legs.lock()[0]);
        assert!(reports(&mut events).is_empty(), "{network}: known already");
        engine.stop(None).await.unwrap();
    }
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
    let bus = cerastream_ipc::EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    engine.inner.lock().state = StreamState::Stopping;
    let refused = engine
        .switch_audio(serde_json::from_value(json!({"audio_input_id": "silence"})).unwrap())
        .await;
    assert!(
        matches!(refused, Err(EngineError::NotStreaming)),
        "Stop has begun: {refused:?}"
    );
    assert!(events.try_recv().is_err(), "no switch is announced");
    assert_eq!(
        report(&engine),
        (Some(AudioLaunch::Single), device.clone(), Some(false))
    );
    let session = engine.inner.lock().session.take();
    if let Some(mut session) = session {
        session.teardown();
    }
}

fn single(seq: Option<u64>, device: &str, silenced: bool) -> SessionAudio {
    SessionAudio {
        session_seq: seq,
        audio_launch: Some(AudioLaunch::Single),
        audio_device: Some(device.into()),
        audio_silenced: Some(silenced),
    }
}

/// A streaming status, as a codec announced now has the engine build one for the session
/// that owns `slot`.
fn status_now(
    engine: &Engine,
    slot: &Arc<parking_lot::Mutex<Option<String>>>,
    events: &mut Receiver<Arc<EventEnvelope>>,
) -> SessionAudio {
    reports(events);
    *slot.lock() = None;
    super::super::probe::NetworkCodecCell::new(
        Arc::clone(slot),
        Some(engine.bus.get().unwrap().clone()),
        Some("test".into()),
        "test".into(),
        cerastream_ipc::events::ActiveEncode::new("h264".into(), "640x480".into(), 30.0),
        None,
    )
    .for_engine(engine)
    .resolve("h264".into());
    engine.inner.lock().assembling = None;
    streaming_status(events)
}

#[tokio::test]
async fn a_single_start_reports_its_device_in_the_result_and_in_every_status() {
    for (what, audio, device, selected) in [
        (
            "device",
            json!({"codec": "opus", "device": "hw:CARD=A"}),
            "hw:CARD=A",
            true,
        ),
        (
            "lost device",
            json!({"codec": "opus", "device": "hw:CARD=A"}),
            "hw:CARD=A",
            false,
        ),
        ("embedded", json!({"codec": "opus"}), "embedded", true),
    ] {
        let (engine, mut events) = engine_and_events();
        let slot = Arc::new(parking_lot::Mutex::new(None));
        let mut start = params(audio);
        if device == "embedded" {
            start.pipeline = "rtmp".into();
        }
        let (owner, build, codec) = (Arc::downgrade(&engine), start.clone(), Arc::clone(&slot));
        engine.set_test_session_factory(Arc::new(move || {
            let engine = owner.upgrade().expect("engine owns its factory");
            // No ALSA card here: an internal start runs the leg on its silence placeholder.
            let mut session = engine.build_session_with_origin(
                &build,
                AudioBackend::Alsa,
                StartOrigin::Internal,
            )?;
            if let Some(branch) = session.audio.as_ref().filter(|_| selected) {
                branch.lock().set_active_by_id("hw:CARD=A")?;
            }
            if device == "embedded" {
                // Nobody publishes to it here, so what it launched runs on a graph that plays.
                let plain = params(json!({"mode": "none"}));
                let launch = std::mem::take(&mut session.launch);
                session = engine.build_session_with_audio_backend(&plain, AudioBackend::Alsa)?;
                session.launch = launch;
            }
            session.transport = Arc::new(NullTransport);
            session.input_codec = Arc::clone(&codec);
            Ok(session)
        }));
        let result = engine.start(start).await.unwrap();
        // Else its recovery decides which leg is selected meanwhile.
        let recovery = {
            let mut inner = engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session.audio_stop.store(true, Ordering::Release);
            session.audio_thread.take()
        };
        if let Some(recovery) = recovery {
            recovery.join().unwrap();
        }
        let seq = result.session_audio.session_seq;
        assert!(seq.is_some(), "{what}");
        let expected = single(seq, device, !selected);
        assert_eq!(result.session_audio, expected, "{what}: start result");
        assert_eq!(
            streaming_status(&mut events),
            expected,
            "{what}: its status"
        );
        let later = status_now(&engine, &slot, &mut events);
        assert_eq!(later, expected, "{what}: later");
        for target in ["hw:CARD=A", "silence", "hw:CARD=A"] {
            let switched = engine
                .switch_audio(serde_json::from_value(json!({"audio_input_id": target})).unwrap())
                .await;
            if device == "embedded" {
                switched.unwrap_err();
                continue;
            }
            switched.unwrap();
            assert_eq!(
                status_now(&engine, &slot, &mut events),
                single(seq, device, target == "silence"),
                "{what}: switched to {target}"
            );
        }
        engine.stop(None).await.unwrap();
    }
}
