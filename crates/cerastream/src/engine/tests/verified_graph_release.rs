use super::*;
use crate::engine::mic_routes::RELEASE_WAIT;
use gst::glib;
use gst::subclass::prelude::*;
use std::sync::mpsc;

struct CloseGate {
    entered: oneshot::Sender<()>,
    resume: mpsc::Receiver<()>,
}

/// A live tone whose close from READY to NULL waits at `gate`.
fn gated_tone(gate: CloseGate) -> gst::Element {
    let bin = gst::Bin::new();
    let input = tone();
    let held = glib::Object::new::<UnlinkableSource>();
    *held.imp().close.lock() = Some(gate);
    bin.add(&held).unwrap();
    bin.add(&input).unwrap();
    let pad = gst::GhostPad::with_target(&input.static_pad("src").unwrap()).unwrap();
    bin.add_pad(&pad).unwrap();
    bin.upcast()
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct UnlinkableSource {
        pub(super) close: Mutex<Option<CloseGate>>,
        pub(super) refuse_null: AtomicBool,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for UnlinkableSource {
        const NAME: &'static str = "CerastreamTestUnlinkableVerifiedMic";
        type Type = super::UnlinkableSource;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for UnlinkableSource {}
    impl GstObjectImpl for UnlinkableSource {}
    impl ElementImpl for UnlinkableSource {
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToNull {
                let gate = self.close.lock().take();
                if let Some(gate) = gate {
                    let _ = gate.entered.send(());
                    let _ = gate.resume.recv_timeout(Duration::from_secs(5));
                }
                if self.refuse_null.load(Ordering::Acquire) {
                    return Err(gst::StateChangeError);
                }
            }
            self.parent_change_state(step)
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_mic_close_after_verified_removal_only_fences_that_reader() {
    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    fixture.add_second_card(&engine);
    let (closing, entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    let reader = gated_tone(CloseGate {
        entered: closing,
        resume: blocked,
    });
    let program = reader.clone();
    let opens = Arc::new(AtomicUsize::new(0));
    let count = opens.clone();
    fixture.open_with(&engine, move |_| {
        Ok(if count.fetch_add(1, Ordering::Relaxed) == 1 {
            program.clone()
        } else {
            tone()
        })
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    let audio = json!({"device":"hw:CARD=Mic4","codec":"opus"});
    started(&launch(&mut peer, audio.clone(), FIRST).await);
    let (branch, pipeline) = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        (session.audio.clone().unwrap(), session.pipeline.clone())
    };
    assert!(reader.has_as_ancestor(&pipeline));
    {
        let mut branch = branch.lock();
        branch.select(crate::audio::AudioLeg::Silence).unwrap();
        assert!(branch.rebuild().is_err());
    }
    entered.await.unwrap();
    assert!(!reader.has_as_ancestor(&pipeline));
    drop(branch);
    drop(pipeline);
    timeout(Duration::from_secs(2), stop(&mut peer))
        .await
        .expect("Stop waited for a removed reader");
    let refused = launch(&mut peer, audio.clone(), FIRST).await;
    assert_eq!(
        refused["error"]["message"],
        "invalid params: audio-device-unavailable: ALSA capture device 'hw:CARD=Mic4' is busy or unavailable",
        "{refused}"
    );
    let alias = json!({"device":"plughw:4,0","codec":"opus"});
    let refused = launch(&mut peer, alias, FIRST).await;
    assert_eq!(
        refused["error"]["message"],
        "invalid params: audio-device-unavailable: ALSA capture device 'plughw:4,0' is busy or unavailable",
        "{refused}"
    );
    assert_eq!(opens.load(Ordering::Relaxed), 2);
    let other = json!({"device":"hw:CARD=Mic5","codec":"opus"});
    started(&launch(&mut peer, other, SECOND).await);
    resume.send(()).unwrap();
    engine.kept_capture.workers_finished();
    assert_eq!(reader.current_state(), gst::State::Null);
    stop(&mut peer).await;
    started(&launch(&mut peer, audio, FIRST).await);
    stop(&mut peer).await;
}

#[test]
fn pending_mic_close_after_quiet_pipewire_replacement_blocks_live_retry() {
    use crate::engine::audio::{
        build_device_audio_source, AudioSafety, InitialAudio, ResolvedAudioDevice,
    };
    use cerastream_core::sources::{
        DeviceRegistry, DiscoveredDevice, NullSink, PipeWireNodeIdentity,
    };

    gst::init().unwrap();
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = std::time::Instant::now();
    registry.observe_added(
        DiscoveredDevice::audio("mic", "mic").with_pipewire_node(PipeWireNodeIdentity {
            node_name: Some("node".into()),
            alsa_card_id: Some("mic".into()),
            ..Default::default()
        }),
        now,
    );
    registry.flush(now);
    let kept = Arc::new(crate::engine::mic_routes::CaptureRelease::default());
    let safety = AudioSafety {
        kept: Some(kept.clone()),
        cancel: None,
    };
    let backend = AudioBackend::Pipewire;
    let device = ResolvedAudioDevice::new(backend, "mic", "node").with_safety(safety.clone());
    let (closing, mut entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    let quiet = gated_tone(CloseGate {
        entered: closing,
        resume: blocked,
    });
    quiet
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
    let opens = Arc::new(AtomicUsize::new(0));
    let count = opens.clone();
    let pipeline = gst::Pipeline::new();
    crate::engine::audio::fix_program_clock(&pipeline, backend);
    let mut branch = build_device_audio_source(
        &pipeline,
        "mic",
        &device,
        Arc::new(move |_| {
            Ok(if count.fetch_add(1, Ordering::Relaxed) == 1 {
                quiet.clone()
            } else {
                tone()
            })
        }),
        InitialAudio::Required,
        "quiet-retry",
    )
    .unwrap();
    branch.end_capture_bridge();
    assert!(!branch.observed_healthy(&registry));
    assert!(branch.device_present(&registry));
    branch.select(crate::audio::AudioLeg::Silence).unwrap();
    assert!(branch.rebuild().is_err());
    entered.try_recv().unwrap();
    assert!(safety.available(backend, "other", "peer"));
    assert!(!safety.available(backend, "mic", "renumbered"));
    assert!(!safety.available(backend, "alias", "node"));
    let retry = branch.rebuild();
    assert_eq!(opens.load(Ordering::Relaxed), 2, "reopened while closing");
    assert!(retry.is_err());
    resume.send(()).unwrap();
    kept.workers_finished();
    branch.rebuild().unwrap();
    assert_eq!(opens.load(Ordering::Relaxed), 3);
}

/// G11: a real native release failure (the verified capture refuses NULL, so
/// its release reports `Unreleased`) is recorded as a quarantined end, and the
/// slot stays fenced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_release_failure_is_recorded_as_quarantined_and_keeps_the_fence() {
    use cerastream_ipc::events::TransitionKind;

    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    fixture.open_with(&engine, |_| Ok(tone()));
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    let launched = launch(
        &mut peer,
        json!({"device":"hw:4,0","backend":"alsa","codec":"opus"}),
        FIRST,
    )
    .await;
    started(&launched);
    let id = launched["result"]["attempt_id"].clone();
    let mut observer = Peer::connect(&server).await;
    let subscribed = observer
        .call(
            "subscribe-events",
            json!({"topics":["status"],"snapshot":true,"authority":true}),
        )
        .await;
    assert_eq!(subscribed["result"]["subscribed"], json!(["status"]));
    observer.next().await;

    let native = glib::Object::new::<UnlinkableSource>();
    native.set_state(gst::State::Ready).unwrap();
    native.imp().refuse_null.store(true, Ordering::Release);
    let (closing, entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    *native.imp().close.lock() = Some(CloseGate {
        entered: closing,
        resume: blocked,
    });
    {
        let mut inner = engine.inner.lock();
        inner
            .session
            .as_ref()
            .unwrap()
            .mic_release
            .as_ref()
            .unwrap()
            .retain(&native);
        let projection = inner.current_params.clone().unwrap();
        Engine::request_internal_transition(&mut inner, TransitionKind::Suspend, projection);
    }
    engine.change_deadlines.lock().teardown_ms = 400;
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();
    resume.send(()).unwrap();

    let quarantined = async {
        loop {
            let frame = observer.next().await["params"].clone();
            if frame["last_end"]["outcome"] == "quarantined" {
                return frame;
            }
        }
    };
    tokio::pin!(quarantined);
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let quarantined = timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                frame = &mut quarantined => return frame,
                _ = tick.tick() => engine.session_retirement_tick(),
            }
        }
    })
    .await
    .expect("no quarantined end was published");
    assert_eq!(quarantined["stream_id"], id, "{quarantined}");
    assert_eq!(
        quarantined["vacant"], false,
        "the slot stays fenced: {quarantined}"
    );
    assert_eq!(quarantined["last_end"]["stream_id"], id, "{quarantined}");
    assert_eq!(quarantined["last_end"]["cause"], "engine", "{quarantined}");
    let refused = peer
        .call("start", serde_json::to_value(race_start_params()).unwrap())
        .await;
    assert_eq!(
        refused["error"]["data"]["code"], "cerastream.state.already_streaming",
        "{refused}"
    );
    native.imp().refuse_null.store(false, Ordering::Release);
    native.set_state(gst::State::Null).unwrap();
}

#[tokio::test]
async fn internal_timeout_restores_opposed_backend_only_on_late_native_ack() {
    for refuse_null in [false, true] {
        internal_timeout_release(refuse_null, false).await;
    }
}

#[tokio::test]
async fn internal_timeout_restores_the_backend_saved_while_null_was_held() {
    internal_timeout_release(false, true).await;
}

async fn internal_timeout_release(refuse_null: bool, reload: bool) {
    use cerastream_ipc::events::{Event, TransitionKind};
    use cerastream_ipc::messages::StreamState;
    use cerastream_ipc::EventBus;

    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    engine.cfg.lock().audio.backend = AudioBackend::Pipewire;
    engine.apply_audio_backend(AudioBackend::Pipewire).unwrap();
    fixture.open_with(&engine, |_| Ok(tone()));
    let bus = EventBus::new();
    let mut events = bus.subscribe();
    engine.set_bus(bus);
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    started(
        &launch(
            &mut peer,
            json!({"device":"hw:4,0","backend":"alsa","codec":"opus"}),
            FIRST,
        )
        .await,
    );

    let native = glib::Object::new::<UnlinkableSource>();
    native.set_state(gst::State::Ready).unwrap();
    native
        .imp()
        .refuse_null
        .store(refuse_null, Ordering::Release);
    let (closing, entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    *native.imp().close.lock() = Some(CloseGate {
        entered: closing,
        resume: blocked,
    });
    {
        let mut inner = engine.inner.lock();
        inner
            .session
            .as_ref()
            .unwrap()
            .mic_release
            .as_ref()
            .unwrap()
            .retain(&native);
        let projection = inner.current_params.clone().unwrap();
        Engine::request_internal_transition(&mut inner, TransitionKind::Suspend, projection);
    }
    engine.change_deadlines.lock().teardown_ms = 400;
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    timeout(Duration::from_secs(3), entered)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if let Event::Error {
                reason: Some(reason),
                ..
            } = &events.recv().await.unwrap().params
            {
                if reason == "internal capture transition failed: teardown_timeout" {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(engine.inner.lock().state, StreamState::Idle);
    let backend_before_ack = engine.monitor_backend();
    if reload {
        let reply = peer
            .call("reload-config", json!({"audio":{"backend":"alsa"}}))
            .await;
        assert_eq!(reply["result"]["applies"], "next-session", "{reply}");
        assert_eq!(engine.cfg.lock().audio.backend, AudioBackend::Alsa);
        assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
        assert_eq!(
            engine.audio_meter.lock().configured_backend(),
            AudioBackend::Alsa
        );
    }

    resume.send(()).unwrap();
    let _lifecycle = engine.lifecycle.lock().await;
    let released = timeout(Duration::from_secs(3), engine.await_session_retirement()).await;
    released.unwrap();
    if refuse_null {
        assert!(
            engine.inner.lock().retiring.is_some(),
            "failed close must quarantine"
        );
        assert_eq!(engine.monitor_backend(), Some(AudioBackend::Alsa));
        native.imp().refuse_null.store(false, Ordering::Release);
        native.set_state(gst::State::Null).unwrap();
    } else {
        assert_eq!(native.current_state(), gst::State::Null);
        assert!(engine.inner.lock().retiring.is_none());
        let saved = if reload {
            AudioBackend::Alsa
        } else {
            AudioBackend::Pipewire
        };
        assert_eq!(engine.monitor_backend(), Some(saved));
        assert_eq!(engine.audio_meter.lock().configured_backend(), saved);
        assert_eq!(engine.cfg.lock().audio.backend, saved);
    }
    assert_eq!(
        backend_before_ack,
        Some(AudioBackend::Alsa),
        "Idle did not acknowledge NULL"
    );
}

#[tokio::test]
async fn quiet_closes_the_unread_pipewire_bridge_while_a_different_open_is_pending() {
    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Pipewire);
    fixture.add_second_pipewire_card();
    engine.cfg.lock().audio.backend = AudioBackend::Alsa;
    engine.apply_audio_backend(AudioBackend::Alsa).unwrap();
    let second_program = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&second_program);
    fixture.open_with(&engine, move |spec| {
        let source = tone();
        if spec.prop_value("target-object") == Some("78") {
            observed.lock().push(source.clone());
        }
        Ok(source)
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    let audio = json!({"codec":"opus","backend":"pipewire","inputs":[
        {"input_id":"source","device":"hw:CARD=Mic4","tracks":[1]},
        {"input_id":"other","device":"hw:CARD=Mic5","tracks":[2]}
    ]});
    started(&launch_proofs(&mut peer, audio, &[FIRST, SECOND]).await);
    let source_b = second_program.lock()[1].clone();
    let bridge_b = source_b
        .parent()
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    assert_eq!(bridge_b.current_state(), gst::State::Playing);

    // Model the native owner left by a timed-out A re-open. It has no ancestry
    // relationship with B's independently playing capture pipeline.
    let attempt_a = tone();
    attempt_a.set_state(gst::State::Ready).unwrap();
    let owner = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .mic_release
        .clone()
        .unwrap();
    owner.retain(&attempt_a);
    let (resume, stalled) = mpsc::channel();
    let (entered, started_work) = mpsc::channel();
    assert_eq!(
        owner.transition(&attempt_a, Duration::from_millis(20), move |_| {
            entered.send(()).unwrap();
            stalled.recv_timeout(Duration::from_secs(5)).unwrap();
        }),
        None
    );
    started_work.recv_timeout(Duration::from_secs(2)).unwrap();

    let reply = peer
        .call(
            "switch-audio",
            json!({"input_id":"other","audio_input_id":"silence"}),
        )
        .await;
    assert_eq!(reply["result"]["bound_device"], "silence", "{reply}");
    let quiet_state = bridge_b.current_state();
    let open_while_stalled = owner.can_open();

    resume.send(()).unwrap();
    assert!(owner.join_native());
    assert_eq!(attempt_a.current_state(), gst::State::Null);
    let reply = peer
        .call(
            "switch-audio",
            json!({"input_id":"other","audio_input_id":"hw:CARD=Mic5"}),
        )
        .await;
    assert_eq!(reply["result"]["bound_device"], "hw:CARD=Mic5", "{reply}");
    assert_eq!(second_program.lock().len(), 4);
    stop(&mut peer).await;
    assert_eq!(quiet_state, gst::State::Null, "quiet left B capturing");
    assert!(!open_while_stalled, "closing B does not acknowledge A");
}

glib::wrapper! {
    pub struct UnlinkableSource(ObjectSubclass<imp::UnlinkableSource>)
        @extends gst::Element, gst::Object;
}

#[tokio::test]
async fn post_ready_assembly_failure_fences_retry_and_meter_backend_restore_until_null() {
    let fixture = Fixture::new();
    let (engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    engine.cfg.lock().audio.backend = AudioBackend::Pipewire;
    engine.apply_audio_backend(AudioBackend::Pipewire).unwrap();
    let (closing, entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    let gate = Mutex::new(Some(CloseGate {
        entered: closing,
        resume: blocked,
    }));
    let opens = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&opens);
    fixture.open_with(&engine, move |_| {
        if count.fetch_add(1, Ordering::AcqRel) == 1 {
            // Only the program open is unlinkable. It reaches READY, then fails
            // to link to the first ALSA drift adapter before a Session exists.
            let source = glib::Object::new::<UnlinkableSource>();
            *source.imp().close.lock() = gate.lock().take();
            return Ok(source.upcast());
        }
        Ok(tone())
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    // Explicit PCM keeps observation valid even when the synthetic monitor's
    // post-switch roster has not yet been seeded.
    let audio = json!({"device":"hw:4,0","codec":"opus","backend":"alsa"});
    let reply = launch(&mut peer, audio.clone(), FIRST).await;
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.internal",
        "{reply}"
    );
    timeout(Duration::from_secs(2), entered)
        .await
        .expect("the READY source was told to close")
        .unwrap();

    assert_eq!(
        engine.monitor_backend(),
        Some(AudioBackend::Alsa),
        "meter restore must remain fenced"
    );
    let reply = launch(&mut peer, audio.clone(), FIRST).await;
    assert_eq!(
        reply["error"]["data"]["code"], "cerastream.state.already_streaming",
        "{reply}"
    );
    assert_eq!(
        opens.load(Ordering::Acquire),
        2,
        "no replacement open before NULL"
    );

    resume.send(()).unwrap();
    engine
        .teardown_bounded(Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(engine.monitor_backend(), Some(AudioBackend::Pipewire));
    started(&launch(&mut peer, audio, FIRST).await);
    assert_eq!(opens.load(Ordering::Acquire), 4);
    stop(&mut peer).await;
}

/// The verified probe close keeps its production bound. A close held past
/// `RELEASE_WAIT` refuses Start at exactly that stage and stays owned; once it
/// reaches NULL, the same engine starts again.
#[tokio::test]
async fn a_verified_probe_close_held_past_its_bound_refuses_start_and_recovers() {
    assert_eq!(RELEASE_WAIT, Duration::from_millis(250));
    let fixture = Fixture::new();
    let (mut engine, _) = test_engine(&fixture, AudioBackend::Alsa);
    let timing = &mut Arc::get_mut(engine.mic_proof.as_mut().unwrap())
        .unwrap()
        .timing;
    timing.enable();
    let timing = timing.clone();
    let (closing, mut entered) = oneshot::channel();
    let (resume, blocked) = mpsc::channel();
    let gate = Mutex::new(Some(CloseGate {
        entered: closing,
        resume: blocked,
    }));
    let probe = Arc::new(Mutex::new(None));
    let held = Arc::clone(&probe);
    let opens = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&opens);
    fixture.open_with(&engine, move |_| {
        // The first open is the probe; its close waits until this test resumes it.
        if count.fetch_add(1, Ordering::AcqRel) == 0 {
            let source = gated_tone(gate.lock().take().unwrap());
            *held.lock() = Some(source.clone());
            return Ok(source);
        }
        Ok(tone())
    });
    let engine = Arc::new(engine);
    let server = Server::new(engine.clone());
    let mut peer = Peer::connect(&server).await;
    let audio = json!({"device":"hw:CARD=Mic4","codec":"opus"});

    let report = timing.launch("held probe close", false);
    let reply = launch(&mut peer, audio.clone(), FIRST).await;
    let stages = report.stages();
    assert_eq!(
        reply["error"]["message"], "invalid params: mic-route-proof-unavailable",
        "{reply}"
    );
    timeout(Duration::from_secs(3), &mut entered)
        .await
        .expect("the probe close reached the gate")
        .unwrap();
    let names: Vec<_> = stages.iter().map(|(_, stage)| *stage).collect();
    assert!(
        names.ends_with(&[
            "probe PLAYING; closing",
            "native worker receipt deadline reached",
            "NULL missing worker receipt",
            "probe close or deadline refused",
        ]),
        "{names:?}"
    );
    let waited = stages[stages.len() - 3]
        .0
        .saturating_sub(stages[stages.len() - 4].0);
    assert!(waited >= RELEASE_WAIT, "refused after {waited:?}");
    let applied = report
        .applied("native worker receipt deadline reached")
        .expect("the close recorded the wait it was given");
    assert!(
        applied <= RELEASE_WAIT,
        "the close waited up to {applied:?}"
    );
    assert_eq!(opens.load(Ordering::Acquire), 1, "the program never opened");
    assert!(
        engine.inner.lock().retiring.is_some(),
        "the held close stays owned"
    );
    drop(report);

    resume.send(()).unwrap();
    {
        let _lifecycle = engine.lifecycle.lock().await;
        timeout(Duration::from_secs(3), engine.await_session_retirement())
            .await
            .expect("the late close released its slot");
    }
    assert!(engine.inner.lock().retiring.is_none());
    assert_eq!(
        probe.lock().as_ref().unwrap().current_state(),
        gst::State::Null
    );
    started(&launch(&mut peer, audio, FIRST).await);
    assert_eq!(opens.load(Ordering::Acquire), 3);
    stop(&mut peer).await;
}
