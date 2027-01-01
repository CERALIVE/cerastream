//! A USB camera and its microphone can share an attachment but fail and return
//! independently. A live change keeps the stream on air, with black for a lost
//! picture and silence for a lost microphone.

use super::*;
use cerastream_core::sources::PipeWireNodeIdentity;
use cerastream_ipc::messages::{ChangeConfigResult, ConfigChangePhase};

use crate::engine::audio::ProgramAudioBranch;
use crate::engine::config_change_tests::kept_link::Receiver;
use crate::engine::egress::EgressHandles;
use crate::engine::passthrough_suspend::RESUME_STABLE_DWELL_MS;

/// The microphone inside camera A, by the ID a saved setup names it with.
pub(in crate::engine::tests) const MIC: &str = "hw:CARD=CameraA";

#[path = "unplug_after_delivery.rs"]
mod after_delivery;
#[path = "encoder_resize.rs"]
mod encoder_resize;

mod microphone {
    use super::*;

    /// Refuses to open, and the number of times it was opened.
    pub static STATE: parking_lot::Mutex<(bool, usize)> = parking_lot::Mutex::new((false, 0));

    pub static REFUSE_BRIDGE: AtomicBool = AtomicBool::new(false);
    pub static PROBE: parking_lot::Mutex<Option<gst::Pipeline>> = parking_lot::Mutex::new(None);
    pub static REFUSED: AtomicUsize = AtomicUsize::new(0);
    pub static ON_REFUSAL: parking_lot::Mutex<Option<Hook>> = parking_lot::Mutex::new(None);
    pub static ON_CLOSE: parking_lot::Mutex<Option<Hook>> = parking_lot::Mutex::new(None);

    /// Takes the place of `pipewiresrc`. Discovery decides whether the microphone is there,
    /// as for a kernel-backed PipeWire node, and [`STATE`] whether it opens.
    #[derive(Default)]
    pub struct Microphone;

    #[glib::object_subclass]
    impl ObjectSubclass for Microphone {
        const NAME: &'static str = "CerastreamStandInMicrophone";
        type Type = super::StandInMicrophone;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Microphone {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| {
                vec![
                    glib::ParamSpecString::builder("target-object").build(),
                    glib::ParamSpecBoxed::builder::<gst::Structure>("stream-properties").build(),
                ]
            })
        }
        fn set_property(&self, _: usize, _: &glib::Value, _: &glib::ParamSpec) {}
        fn property(&self, _: usize, property: &glib::ParamSpec) -> glib::Value {
            property.default_value().clone()
        }

        fn constructed(&self) {
            self.parent_constructed();
            let source = gst::ElementFactory::make("audiotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let bin = self.obj();
            bin.add(&source).unwrap();
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &source.static_pad("src").unwrap(),
            )
            .unwrap();
            bin.add_pad(&pad).unwrap();
        }
    }
    impl GstObjectImpl for Microphone {}
    impl ElementImpl for Microphone {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &"audio/x-raw".parse::<gst::Caps>().unwrap(),
                )
                .unwrap()]
            })
        }
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToNull {
                let hook = ON_CLOSE.lock().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            if step == gst::StateChange::ReadyToPaused {
                let mut state = STATE.lock();
                state.1 += 1;
                let mut refuse = state.0;
                drop(state);
                if REFUSE_BRIDGE.load(Ordering::Acquire) {
                    let pipeline = self
                        .obj()
                        .parent()
                        .unwrap()
                        .downcast::<gst::Pipeline>()
                        .unwrap();
                    let sink = pipeline.iterate_sinks().next().unwrap().unwrap();
                    if sink.is::<gstreamer_app::AppSink>() {
                        REFUSED.fetch_add(1, Ordering::Release);
                        let hook = ON_REFUSAL.lock().take();
                        if let Some(hook) = hook {
                            hook();
                        }
                        refuse = true;
                    } else {
                        *PROBE.lock() = Some(pipeline);
                    }
                }
                if refuse {
                    gst::element_imp_error!(self, gst::ResourceError::NotFound, ["not found"]);
                    return Err(gst::StateChangeError);
                }
            }
            self.parent_change_state(step)
        }
    }
    impl BinImpl for Microphone {}
}

glib::wrapper! {
    pub struct StandInMicrophone(ObjectSubclass<microphone::Microphone>)
        @extends gst::Bin, gst::Element, gst::Object;
}

pub(in crate::engine::tests) fn microphone() -> DiscoveredDevice {
    DiscoveredDevice::audio("Camera A microphone", MIC)
        .with_id(MIC)
        .with_alsa_card_id("CameraA")
        .with_pipewire_node(PipeWireNodeIdentity {
            node_name: Some("alsa_input.camera-a".into()),
            alsa_card_id: Some("CameraA".into()),
            object_serial: Some("77".into()),
            ..Default::default()
        })
}

fn discovery_lists(engine: &Engine, devices: Vec<DiscoveredDevice>) {
    *engine.device_registry_guard() = registry_with_devices(devices);
}

/// Where a change is when the cable comes out.
#[derive(Debug, Clone, Copy)]
enum Unplugged {
    /// The old graph has closed the camera; nothing of the new one is built.
    OldGraphClosed,
    /// The new graph is built and connects.
    NewGraphConnecting,
    /// The new graph is opening the camera to play it.
    NewGraphOpening,
}

/// Streams A with the sound `audio` asks for, from A's own microphone.
async fn streaming(
    fixture: &Fixture,
    passthrough: Option<&str>,
    audio: serde_json::Value,
) -> Arc<Engine> {
    stream_to(fixture, passthrough, audio, None).await
}

pub(in crate::engine::tests) fn register_microphone() {
    gst::Element::register(
        None,
        "pipewiresrc",
        gst::Rank::NONE,
        StandInMicrophone::static_type(),
    )
    .unwrap();
}

pub(super) fn program_engine(
    fixture: &Fixture,
    params: &mut StartParams,
    receiver: Option<&Receiver>,
) -> Engine {
    let mut engine = fixture.routed_engine(AudioBackend::Pipewire);
    if let Some(receiver) = receiver {
        params.srt.port = receiver.port;
        let srt = engine.make_transport_unconnected().unwrap();
        fixture.set_transport(&mut engine, Arc::new(Kept(srt)));
    } else {
        fixture.set_transport(&mut engine, Arc::new(Connecting));
    }
    engine
}

async fn stream_to(
    fixture: &Fixture,
    passthrough: Option<&str>,
    audio: serde_json::Value,
    receiver: Option<&Receiver>,
) -> Arc<Engine> {
    register_microphone();
    let a = bench(fixture.root());
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    let engine = program_engine(fixture, &mut params, receiver);
    discovery_lists(&engine, vec![a, microphone()]);
    params.input_id = Some(A.into());
    params.audio = Some(serde_json::from_value(audio).unwrap());
    let started = engine.start(params.clone()).await;
    started.expect("the Start streams A");
    engine.force_known_good(params);
    // The kernel driver let go of A's node when the stream opened it.
    discovery_lists(&engine, vec![microphone()]);
    Arc::new(engine)
}

/// The next change finds A and its microphone unplugged at `when`.
fn unplug_during_change(engine: &Arc<Engine>, when: Unplugged) {
    let unplug = {
        let engine = Arc::clone(engine);
        move || {
            unplug_a();
            discovery_lists(&engine, vec![]);
        }
    };
    let opened = opened_ports().len();
    match when {
        Unplugged::OldGraphClosed => on_close(opened - 1, unplug),
        Unplugged::NewGraphConnecting => {
            BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(unplug));
        }
        // The change opens A for its probe first, then to play it.
        Unplugged::NewGraphOpening => on_close(opened, move || {
            BUS.lock().as_mut().unwrap().on_open = Some(Box::new(move || {
                unplug();
                BUS.lock().as_mut().unwrap().fault = Some(replug_start::Fault::Persistent);
            }));
        }),
    }
}

async fn resize(engine: &Engine) -> ChangeConfigResult {
    let size = serde_json::json!({"resolution": "1920x1080"});
    let change = engine.change_config(serde_json::from_value(size).unwrap());
    change.await.expect("the Apply runs")
}

fn track() -> serde_json::Value {
    serde_json::json!({"mode": "device", "device": MIC})
}

fn mix() -> serde_json::Value {
    serde_json::json!({"inputs": [{"input_id": MIC, "tracks": [1]}]})
}

/// The one microphone's branch, on its own or in a mix.
fn sound(engine: &Engine) -> Arc<parking_lot::Mutex<ProgramAudioBranch>> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    let mixed = || session.audio_mix.as_ref()?.device_branches().pop();
    let branch = session.audio.clone().or_else(|| Some(mixed()?.1));
    branch.expect("a microphone's branch")
}

fn active_audio(engine: &Engine) -> String {
    sound(engine).lock().active_id()
}

#[test]
fn dirty_camera_records_never_restore_a_microphone_or_a_replaced_unit() {
    use crate::engine::held_devices::beside_closed;
    let name = "dirty_camera_records_never_restore_a_microphone_or_a_replaced_unit";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let mut mic = a.clone().with_id("/dev/video8");
    mic.kind = DeviceKind::Audio;
    let dirty = [mic, a.clone()];
    for (picks, closed) in [(&dirty[..], &[][..]), (&[][..], &dirty[..])] {
        let rows = beside_closed(vec![], picks, closed, |_| false);
        assert_eq!(rows, std::slice::from_ref(&a));
    }
    unplug_a();
    let back = discovered(C, "5-1", &plug("5-1", "5", "9", SERIAL, false));
    let rows = beside_closed(vec![back.clone()], &[], &dirty, |_| false);
    assert_eq!(rows, [back]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_audio_row_with_camera_caps_cannot_fill_a_waiting_pick() {
    let name = "an_audio_row_with_camera_caps_cannot_fill_a_waiting_pick";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let mut row = bench(fixture.root());
    let params = uvc_start(&row, "fixed", Some("off"));
    row.kind = DeviceKind::Audio;
    let engine = engine_with(&fixture, vec![row.clone()]);
    let refused = engine.start(params.clone()).await.unwrap_err();
    assert!(
        matches!(&refused, EngineError::CaptureUnavailable { capture_causes, .. }
            if capture_causes.is_empty()),
        "{refused:?}"
    );
    assert!(opened_ports().is_empty());

    // With a playable spare, Start reaches the check for the missing named camera.
    let spare = discovered(C, "7-1", &plug("7-1", "7", "3", "SPARE", false));
    discovery_lists(&engine, vec![row, spare]);
    let result = engine.start(params).await;
    assert!(
        matches!(&result, Err(EngineError::DeviceNotFound(id)) if id == A),
        "{result:?}"
    );
    assert_eq!(opened_ports(), [Some("7-1")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usb_microphone_stays_out_of_camera_recovery_after_resize() {
    let name = "a_usb_microphone_stays_out_of_camera_recovery_after_resize";
    if !in_own_process(module_path!(), name) {
        return;
    }
    register_microphone();
    // Connecting has no stats, so Apply replaces the link. A healthy SRT link must stay.
    resize_then_lose_camera(None).await;
    let receiver = Receiver::listen();
    resize_then_lose_camera(Some(&receiver)).await;
}

async fn resize_then_lose_camera(receiver: Option<&Receiver>) {
    use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
    let fixture = Fixture::new();
    let mut a = bench(fixture.root());
    a.caps_entries.push(
        CapsEntry::new("video/x-h264")
            .dims(852, 480)
            .framerate("30/1"),
    );
    a.caps_summary = CapsSummary::from_entries(&a.caps_entries);
    let mic = DiscoveredDevice {
        usb_attachment: a.usb_attachment.clone(),
        physical_group_id: a.physical_group_id.clone(),
        platform_hints: a.platform_hints.clone(),
        ..microphone()
    };
    let mut params = uvc_start(&a, "fixed", Some("off"));
    let engine = program_engine(&fixture, &mut params, receiver);
    discovery_lists(&engine, vec![a, mic.clone()]);
    params.resolution = Some("852x480".into());
    params.audio = Some(serde_json::from_value(track()).unwrap());
    engine.start(params.clone()).await.unwrap();
    let started = Instant::now();
    let stream = engine.inner.lock().current_stream().unwrap();
    engine.force_known_good(params);
    discovery_lists(&engine, vec![mic]);

    let expect_program = |stage: &str| {
        if let Some(receiver) = receiver {
            receiver.expect_program(&engine);
        }
        let current = engine.inner.lock().current_stream().unwrap();
        assert_eq!(current, stream, "{stage}");
        eprintln!("{stage}: {current:?} at {:?}", started.elapsed());
    };
    let inventory = || {
        assert_eq!(active_audio(&engine), MIC);
        assert_eq!(active_input(&engine).as_deref(), Some(A));
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let places = session.cameras.places().map(|p| p.id().to_owned());
        let places: Vec<_> = places.collect();
        let targets: Vec<_> = session.capture_targets.keys().cloned().collect();
        let status = session.capture_status().unwrap();
        assert_eq!(status.live_inputs, [A]);
        let lost = status.degraded_inputs.into_iter().map(|d| d.input_id);
        let lost: Vec<_> = lost.collect();
        let size = session.active_encode().resolution;
        eprintln!("{size}: places {places:?}, targets {targets:?}, lost {lost:?}, audio {MIC}");
        (size, places, targets, lost)
    };
    let start = inventory();
    expect_program("Start");
    let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
    tokio::time::sleep(window).await;
    assert!(engine.inner.lock().closed.lock().recent().is_empty());
    eprintln!("Start record expired at {:?}", started.elapsed());
    let result = resize(&engine).await;
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    assert_eq!(result.state, StreamState::Streaming);
    let resized = inventory();
    assert_eq!(start.0, "852x480");
    assert_eq!(resized.0, "1920x1080");
    assert_ne!(start.0, resized.0);
    for (_, places, targets, lost) in [start, resized] {
        assert_eq!(places, [A]);
        assert_eq!(targets, [A]);
        assert!(lost.is_empty());
    }
    expect_program("Applied");

    lose(&engine, A);
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(waiting(&engine).0, [A]);
    assert_eq!(active_audio(&engine), MIC);
    expect_program("Standby");
    engine.stop(None).await.unwrap();
    if let Some(receiver) = receiver {
        receiver.expect_closed();
        eprintln!("Stop: sole SRT caller removed at {:?}", started.elapsed());
    }
}

/// Runs `back`, then waits until the program's sound comes from the microphone.
async fn heard_again(engine: &Engine, back: impl FnOnce()) {
    let switched = Arc::new(Notify::new());
    let switch = sound(engine).lock().output().clone();
    let handler = switch.connect_notify(Some("active-pad"), {
        let switched = Arc::clone(&switched);
        move |_, _| switched.notify_one()
    });
    back();
    let heard = tokio::time::timeout(Duration::from_secs(30), async {
        while active_audio(engine) != MIC {
            switched.notified().await;
        }
    })
    .await;
    switch.disconnect(handler);
    heard.expect("the microphone is heard again");
}

/// A and its microphone are back on the port, at a new address.
fn plug_back_in(engine: &Engine) {
    BUS.lock().as_mut().unwrap().fault = None;
    let interface = plug("5-1", "5", "9", SERIAL, false);
    let a = discovered(A, "5-1", &interface);
    discovery_lists(engine, vec![a, microphone()]);
    engine.capture_rebind_tick();
}

fn stands_by_without_a(engine: &Engine, result: &ChangeConfigResult, case: &str) {
    assert_eq!(
        (result.phase, result.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{case}: {result:?}"
    );
    assert_eq!(active_input(engine).as_deref(), Some(STANDBY_LEG_ID));
    assert_eq!(waiting(engine).0, [A], "{case}");
}

/// A retained SRT connection never dials again. The new graph sets its pace in
/// connect_graph just after handoff, before opening its cameras.
struct Kept(Arc<dyn Transport>);

impl Transport for Kept {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
        self.0.start(cfg)
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        self.0.send(payload)
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        self.0.stats()
    }
    fn set_input_rate_floor(&self, kbps: u32) {
        self.0.set_input_rate_floor(kbps);
        run_hook(|bus| bus.on_connect.take());
    }
    fn stop(&self) {
        self.0.stop();
    }
}

#[test]
fn a_failed_bridge_cannot_bypass_start_route_or_stop() {
    use crate::engine::audio::AudioSafety;
    use crate::engine::audio_mix::ProgramAudioBuild;
    use crate::engine::mic_routes::BoundAudio;

    if !in_own_process(
        module_path!(),
        "a_failed_bridge_cannot_bypass_start_route_or_stop",
    ) {
        return;
    }
    register_microphone();
    let fixture = Fixture::new();
    let engine = fixture.routed_engine(AudioBackend::Pipewire);
    discovery_lists(&engine, vec![microphone()]);
    microphone::REFUSE_BRIDGE.store(true, Ordering::Release);
    let cancel = Arc::new(cerastream_transport::ReconnectCancel::default());
    let safety = AudioSafety {
        cancel: Some(cancel.clone()),
        kept: Some(Arc::default()),
    };
    let audio = serde_json::from_value(track()).unwrap();
    let refusal = |origin, bound| {
        let pipeline = gst::Pipeline::new();
        let mux = gst::ElementFactory::make("mpegtsmux").build().unwrap();
        pipeline.add(&mux).unwrap();
        let result = engine.build_single_program_audio(&ProgramAudioBuild {
            pipeline: &pipeline,
            mux: &mux,
            audio: Some(&audio),
            is_network: false,
            backend: AudioBackend::Pipewire,
            origin,
            bound,
            safety: &safety,
        });
        match result {
            Err(error) => error,
            Ok((_, active)) => panic!("{origin:?} unexpectedly launched on {active:?}"),
        }
    };
    let no_local = Arc::new(BoundAudio::no_local());
    assert!(matches!(
        refusal(StartOrigin::Internal, Some(&no_local)),
        EngineError::ParamsInvalid(reason) if reason == "mic-route-proof-unavailable"
    ));
    assert_eq!(microphone::STATE.lock().1, 0);
    assert!(matches!(
        refusal(StartOrigin::Operator, None),
        EngineError::ParamsInvalid(reason) if reason.starts_with("audio-device-unavailable:")
    ));
    assert_eq!(microphone::REFUSED.load(Ordering::Acquire), 1);
    // Automatic transitions use Internal too, but are not undoing an Apply.
    assert!(!engine.inner.lock().rebuild.restoring);
    assert!(matches!(
        refusal(StartOrigin::Internal, None),
        EngineError::ParamsInvalid(reason) if reason.starts_with("audio-device-unavailable:")
    ));
    assert_eq!(microphone::REFUSED.load(Ordering::Acquire), 2);
    assert!(cancel.check().is_ok());

    // Stop arrives at the very open that rollback could otherwise replace with silence.
    engine.inner.lock().rebuild.restoring = true;
    *microphone::ON_REFUSAL.lock() = Some(Box::new(move || cancel.cancel()));
    assert!(matches!(
        refusal(StartOrigin::Internal, None),
        EngineError::StartCancelled
    ));
    assert_eq!(microphone::REFUSED.load(Ordering::Acquire), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_losing_the_microphone_after_probe_keeps_the_same_stream() {
    if !in_own_process(
        module_path!(),
        "rollback_losing_the_microphone_after_probe_keeps_the_same_stream",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let engine = stream_to(&fixture, None, track(), Some(&receiver)).await;
    let stream = engine.inner.lock().current_stream().unwrap();
    receiver.expect_program(&engine);
    receiver.expect_tracks(&engine);

    // NewGraphConnecting: only A leaves discovery. Its microphone still probes.
    on_close(opened_ports().len() - 1, || {
        BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(|| {
            unplug_a();
            microphone::REFUSE_BRIDGE.store(true, Ordering::Release);
        }));
    });
    let result = resize(&engine).await;
    let probe = microphone::PROBE.lock().take().expect("rollback probe");
    assert_eq!(probe.current_state(), gst::State::Null);
    let refused = microphone::REFUSED.load(Ordering::Acquire);
    assert!(refused > 0, "program bridge never opened: {result:?}");
    eprintln!("probe closed at NULL, refused {refused} program open(s): {result:?}");
    stands_by_without_a(&engine, &result, "after microphone probe");
    assert_eq!(result.reason.as_deref(), Some("no_camera"));
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    assert_eq!(active_audio(&engine), "silence");
    eprintln!(
        "standby: {:?}, {}",
        active_input(&engine),
        active_audio(&engine)
    );
    receiver.expect_program(&engine);
    receiver.expect_tracks(&engine);

    plug_back_in(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(active_audio(&engine), "silence");
    heard_again(&engine, || {
        microphone::REFUSE_BRIDGE.store(false, Ordering::Release);
    })
    .await;
    assert_eq!(engine.inner.lock().current_stream().unwrap(), stream);
    assert_eq!(engine.inner.lock().state, StreamState::Streaming);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(active_audio(&engine), MIC);
    eprintln!(
        "returned: {:?}, {}",
        active_input(&engine),
        active_audio(&engine)
    );
    receiver.expect_program(&engine);
    receiver.expect_tracks(&engine);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
    receiver.check_timeline();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passthrough_rollback_standby_and_resume_keep_program_time() {
    if !in_own_process(
        module_path!(),
        "passthrough_rollback_standby_and_resume_keep_program_time",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let receiver = Receiver::listen();
    let engine = stream_to(&fixture, Some("on"), track(), Some(&receiver)).await;
    let passed = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode()
            .passthrough
    };
    assert_eq!(passed(), Some(true));
    receiver.expect_tracks(&engine);
    unplug_during_change(&engine, Unplugged::OldGraphClosed);
    let result = resize(&engine).await;
    stands_by_without_a(&engine, &result, "passthrough");
    assert_eq!(passed(), Some(false));
    receiver.expect_tracks(&engine);
    plug_back_in(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    receiver.expect_tracks(&engine);
    engine.passthrough_suspend_tick_at(
        Instant::now() + Duration::from_millis(RESUME_STABLE_DWELL_MS),
    );
    super::change_presence::run_queued(&engine).await;
    assert_eq!(passed(), Some(true));
    receiver.expect_tracks(&engine);
    engine.stop(None).await.unwrap();
    receiver.expect_closed();
    receiver.check_timeline();
}

/// The ROCK's Pocket 3, unplugged during a live size change: the change found no camera,
/// its rollback found no microphone either, and the stream ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_unplugged_with_its_microphone_during_a_change_keeps_the_stream() {
    if !in_own_process(
        module_path!(),
        "a_camera_unplugged_with_its_microphone_during_a_change_keeps_the_stream",
    ) {
        return;
    }
    for passthrough in [None, Some("on")] {
        for when in [
            Unplugged::OldGraphClosed,
            Unplugged::NewGraphConnecting,
            Unplugged::NewGraphOpening,
        ] {
            let case = format!("passthrough {passthrough:?}, {when:?}");
            let fixture = Fixture::new();
            let engine = streaming(&fixture, passthrough, track()).await;
            unplug_during_change(&engine, when);
            let result = resize(&engine).await;
            stands_by_without_a(&engine, &result, &case);
            assert_eq!(active_audio(&engine), "silence", "{case}");

            plug_back_in(&engine);
            assert_eq!(active_input(&engine).as_deref(), Some(A), "{case}");
            engine.passthrough_suspend_tick_at(
                Instant::now() + Duration::from_millis(RESUME_STABLE_DWELL_MS),
            );
            let resumes = {
                let inner = engine.inner.lock();
                inner.intent.pending.as_ref().map(|request| request.kind)
            };
            let resume = passthrough.map(|_| TransitionKind::Resume);
            assert_eq!(resumes, resume, "{case}");
            engine.stop(None).await.expect("the stream stops");
        }
    }
}

/// The stream's egress, and every keyframe its encoder is asked for from now on.
fn keyframes(engine: &Engine) -> (EgressHandles, std::sync::mpsc::Receiver<()>) {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    let (asked, requests) = std::sync::mpsc::channel();
    let encoder = session.encoder.as_ref().expect("a transcode");
    let src = encoder.static_pad("src").unwrap();
    src.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
        let event = info.event().expect("an event probe");
        if gstreamer_video::UpstreamForceKeyUnitEvent::parse(event).is_ok() {
            let _ = asked.send(());
        }
        gst::PadProbeReturn::Ok
    });
    (session.egress.clone(), requests)
}

/// The network came back just before the change: the keyframe asked for then goes with the
/// old stream. The one that stands by in black answers its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_keyframe_never_crosses_a_change_into_the_stand_by() {
    if !in_own_process(
        module_path!(),
        "a_recovery_keyframe_never_crosses_a_change_into_the_stand_by",
    ) {
        return;
    }
    const WAIT: Duration = Duration::from_secs(10);
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, track()).await;
    let (old, old_requests) = keyframes(&engine);
    let (step, steps) = std::sync::mpsc::channel();
    let cancel = Arc::clone(&old.reconnect_cancel);
    *old.before_keyframe_claim.lock() = Some(Box::new(move || {
        step.send("claiming").unwrap();
        if cancel.wait(WAIT).is_err() {
            step.send("retired").unwrap();
        }
    }));
    old.recovery_keyframe.store(true, Ordering::Release);
    assert_eq!(steps.recv_timeout(WAIT), Ok("claiming"));

    unplug_during_change(&engine, Unplugged::OldGraphClosed);
    let result = resize(&engine).await;
    stands_by_without_a(&engine, &result, "keyframe");
    assert_eq!(steps.recv_timeout(WAIT), Ok("retired"));
    assert!(old_requests.try_recv().is_err(), "the old encoder is asked");

    let (new, requests) = keyframes(&engine);
    assert!(!new.recovery_keyframe.load(Ordering::Acquire));
    new.recovery_keyframe.store(true, Ordering::Release);
    assert_eq!(requests.recv_timeout(WAIT), Ok(()));
    plug_back_in(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    engine.stop(None).await.expect("the stream stops");
    assert!(requests.try_recv().is_err(), "asked twice");
}

/// A mix names each microphone, and one that discovery does not list is refused before
/// anything is built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mixed_microphone_unplugged_with_its_camera_keeps_the_stream() {
    if !in_own_process(
        module_path!(),
        "a_mixed_microphone_unplugged_with_its_camera_keeps_the_stream",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, mix()).await;
    unplug_during_change(&engine, Unplugged::OldGraphClosed);
    let result = resize(&engine).await;
    stands_by_without_a(&engine, &result, "mix");
    plug_back_in(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    engine.stop(None).await.expect("the stream stops");
}

/// A stream that lost only its microphone goes on in silence. A change is still refused
/// for it, as before, but it no longer takes the picture off air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_the_microphone_is_gone_keeps_the_stream() {
    if !in_own_process(
        module_path!(),
        "a_change_after_the_microphone_is_gone_keeps_the_stream",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, track()).await;
    discovery_lists(&engine, vec![]);
    let result = resize(&engine).await;
    assert_eq!(result.phase, ConfigChangePhase::Reverted, "{result:?}");
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(active_audio(&engine), "silence");
    heard_again(&engine, || discovery_lists(&engine, vec![microphone()])).await;
    engine.stop(None).await.expect("the stream stops");
}

/// A microphone that is still listed but does not open is as lost as one that is not, on
/// its own or in a mix. The change and its rollback each try it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_while_the_microphone_does_not_open_keeps_the_stream() {
    if !in_own_process(
        module_path!(),
        "a_change_while_the_microphone_does_not_open_keeps_the_stream",
    ) {
        return;
    }
    for audio in [track(), mix()] {
        let case = audio.to_string();
        let fixture = Fixture::new();
        let engine = streaming(&fixture, None, audio).await;
        *microphone::STATE.lock() = (true, 0);
        let result = resize(&engine).await;
        assert_eq!(
            (result.phase, result.state, microphone::STATE.lock().1),
            (ConfigChangePhase::Reverted, StreamState::Streaming, 2),
            "{case}: {result:?}"
        );
        assert_eq!(active_input(&engine).as_deref(), Some(A), "{case}");
        assert_eq!(active_audio(&engine), "silence", "{case}");
        heard_again(&engine, || microphone::STATE.lock().0 = false).await;
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Picture-in-picture of A over a second camera, with a third plugged in and listed first.
/// Without A, the rollback shows the second camera, as the live loss of A does. The layout
/// comes back with A, whatever number A returns under.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_without_its_composition_primary_never_shows_a_third_camera() {
    if !in_own_process(
        module_path!(),
        "a_rollback_without_its_composition_primary_never_shows_a_third_camera",
    ) {
        return;
    }
    const SECOND: &str = "/dev/video4";
    let fixture = Fixture::new();
    let engine = streaming(&fixture, None, track()).await;
    let third = discovered(C, "7-1", &plug("7-1", "7", "3", "THIRD", false));
    let second = discovered(SECOND, "8-1", &plug("8-1", "8", "3", "SECOND", false));
    let others = vec![third, second];
    let plugged_in = others.clone();
    // No host has the compositor, so the layout is put on record rather than streamed, and
    // the change takes it off: one that keeps it is refused before it starts.
    {
        let mut inner = engine.inner.lock();
        let mut composed = inner.current_params.clone().unwrap();
        let layout = serde_json::json!({"secondary_input_id": SECOND, "layout": "pip-top-right"});
        composed.composition = serde_json::from_value(layout).unwrap();
        inner.intent.intended = Some(composed.clone());
        inner.current_params = Some(composed.clone());
        drop(inner);
        engine.force_known_good(composed);
    }
    discovery_lists(&engine, [others.clone(), vec![microphone()]].concat());
    on_close(opened_ports().len() - 1, {
        let engine = Arc::clone(&engine);
        move || {
            unplug_a();
            discovery_lists(&engine, others);
        }
    });
    let change = serde_json::json!({"composition": null, "resolution": "1920x1080"});
    let change = engine.change_config(serde_json::from_value(change).unwrap());
    let result = change.await.expect("the Apply runs");
    assert_eq!(
        (result.phase, result.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{result:?}"
    );
    assert_eq!(active_input(&engine).as_deref(), Some(SECOND));

    const RETURNED: &str = "/dev/video9";
    let a = DiscoveredDevice {
        // The bench names a record's serial after its node, and this is still A.
        serial: Some("UVC_Camera_video2".into()),
        ..discovered(RETURNED, "5-1", &plug("5-1", "5", "9", SERIAL, false))
    };
    discovery_lists(&engine, [plugged_in, vec![a, microphone()]].concat());
    engine.capture_rebind_tick();
    {
        let mut inner = engine.inner.lock();
        let ctx = inner.session.as_mut().unwrap().rebind.as_mut().unwrap();
        let back = ctx.committed_at.get_mut(RETURNED);
        let back = back.expect("A is opened again");
        *back = back
            .checked_sub(Duration::from_millis(RESUME_STABLE_DWELL_MS))
            .unwrap();
    }
    engine.composition_suspend_tick();
    let resume = engine.inner.lock().intent.take_pending();
    let resume = resume.expect("the layout resumes");
    assert_eq!(resume.kind, TransitionKind::Resume);
    assert_eq!(resume.projection.input_id.as_deref(), Some(RETURNED));
    assert!(resume.projection.composition.is_some());
    engine.stop(None).await.expect("the stream stops");
}
