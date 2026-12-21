use super::*;
use crate::engine::mic_routes::tests::{Fixture, FIRST, SECOND};
use crate::engine::mic_routes::VERIFIED_PROBE_MAX;
use parking_lot::Mutex;
use std::sync::atomic::AtomicBool;
use tokio::sync::{oneshot, Notify};

#[derive(Default)]
pub(super) struct Output(Notify);

impl Transport for Output {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        self.0.notify_one();
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }

    fn stop(&self) {}
}

pub(super) fn test_engine(fixture: &Fixture, backend: AudioBackend) -> (Engine, Arc<Output>) {
    gst::init().unwrap();
    let mut engine = fixture.routed_engine(backend);
    let output = Arc::new(Output::default());
    fixture.set_transport(&mut engine, output.clone());
    (engine, output)
}

/// For tests whose subject is not the verified probe-close bound: each close
/// may use the rest of the probe's own budget, so a host stall past
/// `RELEASE_WAIT` cannot refuse their Start. The production bound stays proven
/// by `release::a_verified_probe_close_held_past_its_bound_refuses_start_and_recovers`.
fn stall_tolerant_engine(fixture: &Fixture, backend: AudioBackend) -> (Engine, Arc<Output>) {
    let (mut engine, output) = test_engine(fixture, backend);
    Arc::get_mut(engine.mic_proof.as_mut().unwrap())
        .unwrap()
        .close_wait = Some(VERIFIED_PROBE_MAX);
    (engine, output)
}

pub(super) fn tone() -> gst::Element {
    gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap()
}

pub(super) async fn launch(peer: &mut Peer, audio: Value, proof: &str) -> Value {
    launch_proofs(peer, audio, &[proof]).await
}

async fn launch_proofs(peer: &mut Peer, audio: Value, proofs: &[&str]) -> Value {
    let id = peer.prepare().await;
    let mut args = start_with(&id);
    args["video_passthrough"] = json!("off");
    args["resolution"] = json!("852x480");
    args["framerate"] = json!(25);
    args["audio"] = audio;
    args["mic_route_proofs"] = json!(proofs);
    peer.call("start-verified", args).await
}

pub(super) fn started(value: &Value) {
    assert_eq!(value["result"]["state"], "streaming", "{value}");
}

#[tokio::test]
async fn serial_guarded_mix_spends_one_build_budget_on_four_distinct_legs() {
    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Pipewire);
    fixture.add_second_pipewire_card();
    // Use live native observation for the exact PCM aliases on both cards.
    engine.cfg.lock().audio.backend = AudioBackend::Alsa;
    engine.apply_audio_backend(AudioBackend::Alsa).unwrap();
    engine.change_deadlines.lock().build_ms = 2_000;
    let opens = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&opens);
    fixture.open_with(&engine, move |spec| {
        let source = tone();
        let mut opens = observed.lock();
        opens.push((
            spec.prop_value("target-object").unwrap().to_owned(),
            source.clone(),
        ));
        if opens.len() % 2 == 0 {
            source
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                    // The latency is the input under test: each bridge delivers
                    // within its own timeout, but four such legs exceed the build.
                    std::thread::sleep(Duration::from_millis(750));
                    gst::PadProbeReturn::Remove
                });
        }
        Ok(source)
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    let audio = json!({"codec":"opus","backend":"pipewire","inputs":[
        {"input_id":"source","device":"hw:4,0","tracks":[1]},
        {"input_id":"second","device":"hw:5,1","tracks":[2]},
        {"input_id":"third","device":"plughw:4,0","tracks":[1]},
        {"input_id":"fourth","device":"plughw:5,1","tracks":[2]}
    ]});
    let proofs = [FIRST, SECOND, FIRST, SECOND];
    let checked = peer
        .call(
            "check-mic-routes",
            json!({
                "audio":audio, "network":false,
                "operation":{"kind":"verify","expected":proofs}
            }),
        )
        .await;
    assert_eq!(
        checked["result"],
        json!({"status":"checked","proofs":proofs})
    );
    let start = std::time::Instant::now();
    let reply = launch_proofs(&mut peer, audio, &proofs).await;
    let elapsed = start.elapsed();
    if reply["result"]["state"] == "streaming" {
        stop(&mut peer).await;
    }
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.params.invalid",
        "{reply}"
    );
    assert_eq!(reply["error"]["message"], "invalid params: audio-device-unavailable: PipeWire capture device '77' is busy or unavailable", "{reply}");
    assert!(
        elapsed < Duration::from_millis(2_650),
        "wait escaped the build budget"
    );
    assert_eq!(
        opens
            .lock()
            .iter()
            .map(|(target, _)| target.as_str())
            .collect::<Vec<_>>(),
        ["77", "77", "78", "78", "77", "77"],
        "the fourth leg must not open"
    );
    engine
        .teardown_bounded(Duration::from_secs(3))
        .await
        .unwrap();
    assert!(opens
        .lock()
        .iter()
        .all(|(_, source)| source.current_state() == gst::State::Null));
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
}

async fn stop(peer: &mut Peer) {
    let response = peer.call("stop", Value::Null).await;
    assert_eq!(response["result"]["state"], "idle", "{response}");
}

#[tokio::test]
async fn unchanged_pipewire_roster_keeps_serial_and_recycled_row_refuses_rebuild() {
    let fixture = Fixture::new();
    let (engine, _) = stall_tolerant_engine(&fixture, AudioBackend::Pipewire);
    let targets = Arc::new(Mutex::new(Vec::new()));
    let opened = Arc::clone(&targets);
    fixture.open_with(&engine, move |spec| {
        opened
            .lock()
            .push(spec.prop_value("target-object").unwrap().to_owned());
        Ok(tone())
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    started(
        &launch(
            &mut peer,
            json!({"device":"hw:CARD=Mic4","codec":"opus"}),
            FIRST,
        )
        .await,
    );

    let (branch, actuator) = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.audio_stop.store(true, Ordering::Release);
        (
            session.audio.as_ref().unwrap().clone(),
            session.audio_thread.take().unwrap(),
        )
    };
    actuator.join().unwrap();

    let observe = || {
        branch
            .lock()
            .observed_healthy(&engine.device_registry_guard())
    };
    observe();
    branch.lock().rebuild().unwrap();
    assert_eq!(
        &*targets.lock(),
        &["77", "77"],
        "no rebuild on a name-only comparison"
    );

    branch.lock().end_capture_bridge();
    assert!(
        !observe(),
        "an exact, pinned source still needs error recovery"
    );
    branch.lock().rebuild().unwrap();
    assert_eq!(&*targets.lock(), &["77", "77", "77"]);

    fixture.repoint_pipewire_roster(&engine); // A is still in the synthetic daemon.
    let reply = peer
        .call(
            "check-mic-routes",
            json!({
                "audio":{"device":"hw:CARD=Mic4"},
                "network":false,
                "operation":{"kind":"verify","expected":[SECOND]}
            }),
        )
        .await;
    assert_eq!(
        reply["result"],
        json!({"status":"checked","proofs":[SECOND]})
    );
    assert!(!observe(), "the new roster row must not count as A");
    let error = branch.lock().rebuild().unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid params: mic-route-proof-unavailable"
    );
    assert_eq!(
        &*targets.lock(),
        &["77", "77", "77"],
        "B must never reach source creation"
    );
    stop(&mut peer).await;
}

#[tokio::test]
async fn verified_mix_rebind_after_silence_keeps_the_binding_and_refuses_recycled_attachment() {
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let fixture = Fixture::new();
        let (engine, _) = stall_tolerant_engine(&fixture, backend);
        let targets = Arc::new(Mutex::new(Vec::new()));
        let opened = Arc::clone(&targets);
        let (property, exact) = match backend {
            AudioBackend::Alsa => ("device", "hw:4,0"),
            AudioBackend::Pipewire => ("target-object", "77"),
        };
        fixture.open_with(&engine, move |spec| {
            opened
                .lock()
                .push(spec.prop_value(property).unwrap().to_owned());
            Ok(tone())
        });
        let server = Server::new(Arc::new(engine));
        let mut owner = Peer::connect(&server).await;
        let audio = json!({"codec":"opus","inputs":[
            {"input_id":"source","device":"hw:CARD=Mic4","tracks":[1]}
        ]});
        started(&launch(&mut owner, audio, FIRST).await);
        drop(owner);
        let mut peer = Peer::connect(&server).await;
        for binding in ["silence", "hw:CARD=Mic4", "silence"] {
            let reply = peer
                .call(
                    "switch-audio",
                    json!({"input_id":"source","audio_input_id":binding}),
                )
                .await;
            assert_eq!(
                reply["result"]["bound_device"], binding,
                "{backend:?}: {reply}"
            );
        }
        assert_eq!(
            &*targets.lock(),
            &[exact; 4],
            "both verified probes and opens must be pinned"
        );
        fixture.next_usb_address(); // Same selector, proof and udev row; a different attachment.
        let reply = peer
            .call(
                "switch-audio",
                json!({"input_id":"source","audio_input_id":"hw:CARD=Mic4"}),
            )
            .await;
        assert_eq!(
            reply["error"]["message"], "invalid params: mic-route-proof-unavailable",
            "{backend:?}: {reply}"
        );
        assert_eq!(&*targets.lock(), &[exact; 4]);
        stop(&mut peer).await;
    }
}

#[tokio::test]
async fn change_config_rolls_back_with_confirmed_as_binding_not_unconfirmed_bs() {
    for recycled in [false, true] {
        let fixture = Fixture::new();
        let (mut engine, output) = stall_tolerant_engine(&fixture, AudioBackend::Alsa);
        let timing = &mut Arc::get_mut(engine.mic_proof.as_mut().unwrap())
            .unwrap()
            .timing;
        timing.enable();
        let timing = timing.clone();
        let miss = Arc::new(AtomicBool::new(false));
        let fail_candidate = Arc::clone(&miss);
        let targets = Arc::new(Mutex::new(Vec::new()));
        let opened = Arc::clone(&targets);
        fixture.open_with(&engine, move |spec| {
            opened
                .lock()
                .push(spec.prop_value("device").unwrap().to_owned());
            if fail_candidate.swap(false, Ordering::AcqRel) {
                return Err(EngineError::Internal("fixture-config-candidate".into()));
            }
            Ok(tone())
        });
        let engine = Arc::new(engine);
        let server = Server::new(engine.clone());
        let mut peer = Peer::connect(&server).await;
        let audio = |device| json!({"device":device,"codec":"opus"});
        let report = timing.launch("A", recycled);
        started(&launch(&mut peer, audio("hw:CARD=Mic4"), FIRST).await);
        drop(report);
        timeout(Duration::from_secs(3), async {
            while engine.known_good_confirmed().is_none() {
                output.0.notified().await;
                engine.known_good_tick();
            }
        })
        .await
        .expect("A must satisfy the real outcome gate");
        let confirmed = engine.known_good.lock().confirmed_target().unwrap();
        stop(&mut peer).await;

        let (selection, target) = if recycled {
            fixture.recycle_first_card();
            ("hw:CARD=Mic4", "hw:4,0")
        } else {
            fixture.add_second_card(&engine);
            ("hw:CARD=Mic5", "hw:5,1")
        };
        let report = timing.launch("B", recycled);
        started(&launch(&mut peer, audio(selection), SECOND).await);
        drop(report);
        // Exercise rollback from an unproven graph to a prior graph of the
        // same stream. Seeding the confirmed receipt here preserves the exact
        // native binding assertions without treating an ended stream as proof.
        engine.known_good.lock().confirm(confirmed);
        miss.store(true, Ordering::Release);
        let reply = peer.call("change-config", json!({"framerate": 30})).await;
        if recycled {
            assert_eq!(reply["result"]["phase"], "rollback_failed", "{reply}");
            assert!(
                reply["result"]["reason"]
                    .as_str()
                    .unwrap()
                    .ends_with("rollback: invalid params: mic-route-proof-unavailable"),
                "{reply}"
            );
            assert_eq!(
                &*targets.lock(),
                &["hw:4,0"; 5],
                "B's still-valid binding must not reopen recycled A"
            );
        } else {
            assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
            assert_eq!(
                &*targets.lock(),
                &["hw:4,0", "hw:4,0", target, target, target, "hw:4,0", "hw:4,0"]
            );
            stop(&mut peer).await;
        }
    }
}

#[tokio::test]
async fn retained_backend_check_and_start_work_against_opposite_defaults() {
    for (retained, default, wire, factory) in [
        (
            AudioBackend::Alsa,
            AudioBackend::Pipewire,
            "alsa",
            "alsasrc",
        ),
        (
            AudioBackend::Pipewire,
            AudioBackend::Alsa,
            "pipewire",
            "pipewiresrc",
        ),
    ] {
        let fixture = Fixture::new();
        let (engine, _) = stall_tolerant_engine(&fixture, retained);
        engine.cfg.lock().audio.backend = default;
        engine.apply_audio_backend(default).unwrap();
        let factories = Arc::new(Mutex::new(Vec::new()));
        let opened = Arc::clone(&factories);
        fixture.open_with(&engine, move |spec| {
            opened.lock().push(spec.factory.clone());
            Ok(tone())
        });
        let engine = Arc::new(engine);
        let server = Server::new(engine.clone());
        let mut peer = Peer::connect(&server).await;
        let audio = json!({"device":"hw:CARD=Mic4","codec":"opus","backend":wire});
        let reply = peer
            .call(
                "check-mic-routes",
                json!({
                    "audio":audio,"network":false,"operation":{"kind":"verify","expected":[FIRST]}
                }),
            )
            .await;
        assert_eq!(
            reply["result"],
            json!({"status":"checked","proofs":[FIRST]}),
            "{retained:?}: {reply}"
        );
        assert!(factories.lock().is_empty(), "Check cannot open capture");
        assert_eq!(
            engine.monitor_backend(),
            Some(default),
            "Check cannot switch the monitor"
        );

        started(&launch(&mut peer, audio, FIRST).await);
        assert_eq!(&*factories.lock(), &[factory, factory]);
        assert_eq!(engine.monitor_backend(), Some(retained));
        assert_eq!(engine.cfg.lock().audio.backend, default);
        stop(&mut peer).await;
        assert_eq!(engine.monitor_backend(), Some(default));
    }
}

#[path = "verified_graph_release.rs"]
mod release;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_shape_start_forms_and_receipts_are_attempt_scoped() {
    for form in ["plain", "positional", "scoped", "verified"] {
        for shaped in [false, true] {
            let fixture = Fixture::new();
            let (engine, output) = stall_tolerant_engine(&fixture, AudioBackend::Alsa);
            fixture.open_with(&engine, |_| Ok(tone()));
            let engine = Arc::new(engine);
            let server = Server::new(engine.clone());
            let (mut peer, instance) = Peer::handshake(&server).await;
            let mut params = serde_json::to_value(race_start_params()).unwrap();
            params["resolution"] = json!("852x480");
            if shaped {
                params["picture_shape"] = json!("vertical");
                params["locked_size"] = json!("1080x1920");
            }
            if form == "positional" {
                let mut seq = vec![
                    params["pipeline"].clone(),
                    params["srt"].clone(),
                    params["bitrate"].clone(),
                    Value::Null,
                    Value::Null,
                    params["resolution"].clone(),
                ];
                if shaped {
                    seq.resize(12, Value::Null);
                    seq.extend([json!("vertical"), json!("1080x1920")]);
                }
                params = json!(seq);
            }
            if matches!(form, "scoped" | "verified") {
                params["attempt_id"] = peer.prepare().await;
            }
            let method = if form == "verified" {
                params["audio"] = json!({"device":"hw:CARD=Mic4","codec":"opus"});
                params["mic_route_proofs"] = json!([FIRST]);
                "start-verified"
            } else {
                "start"
            };
            let delivered = output.0.notified();
            let reply = peer.call(method, params.clone()).await;
            started(&reply);
            let result = &reply["result"];
            if shaped {
                assert_eq!(result["locked_size"], "1080x1920");
            } else {
                assert!(result.get("locked_size").is_none());
                println!("legacy-{form} {result}");
            }
            if matches!(form, "scoped" | "verified") {
                assert_eq!(result["attempt_id"], params["attempt_id"]);
            }
            timeout(Duration::from_secs(5), delivered).await.unwrap();
            if shaped {
                let encoder = engine
                    .inner
                    .lock()
                    .session
                    .as_ref()
                    .unwrap()
                    .encoder
                    .clone()
                    .unwrap();
                // Transport may deliver audio before the first video frame.
                let (send, video) = std::sync::mpsc::channel();
                encoder.static_pad("src").unwrap().add_probe(
                    gst::PadProbeType::BUFFER,
                    move |pad, _| {
                        let _ = send.send(pad.current_caps());
                        gst::PadProbeReturn::Remove
                    },
                );
                let caps = video
                    .recv_timeout(Duration::from_secs(5))
                    .expect("encoded video")
                    .expect("negotiated caps");
                let encoded = caps.structure(0).unwrap();
                assert_eq!(encoded.get::<i32>("width").unwrap(), 1080);
                assert_eq!(encoded.get::<i32>("height").unwrap(), 1920);
            }
            if shaped && form == "scoped" {
                let key = json!({"stream_id":params["attempt_id"],"attempt_id":"resize","instance_id":instance});
                let mut delta = key.clone();
                delta.as_object_mut().unwrap().remove("instance_id");
                delta["receipt"] = json!(true);
                delta["resolution"] = json!("852x480");
                let applied = peer.call("change-config", delta).await;
                assert_eq!(applied["result"]["locked_size"], "480x852", "{applied}");
                let next = peer
                    .call("change-config", json!({"picture_shape":"widescreen"}))
                    .await;
                assert_eq!(next["result"]["locked_size"], "852x480");
                let receipt = peer.call("get-change-receipt", key).await;
                assert_eq!(
                    receipt["result"],
                    json!({"status":"settled","phase":"applied","locked_size":"480x852"})
                );
            }
            stop(&mut peer).await;
        }
    }
}
