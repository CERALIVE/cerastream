//! A USB camera with a microphone takes both along when it is unplugged. In the middle of
//! a live change that leaves neither the new settings nor the proven ones anything to
//! open: the stream stays on air, black and silent, until both are back.

use super::*;
use cerastream_core::sources::PipeWireNodeIdentity;
use cerastream_ipc::messages::{ChangeConfigResult, ConfigChangePhase};

use crate::engine::passthrough_suspend::RESUME_STABLE_DWELL_MS;

/// The microphone inside camera A, by the ID a saved setup names it with.
const MIC: &str = "hw:CARD=CameraA";

mod microphone {
    use super::*;

    /// Takes the place of `pipewiresrc`. Discovery alone decides whether the microphone
    /// is there, as for a kernel-backed PipeWire node.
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
    }
    impl BinImpl for Microphone {}
}

glib::wrapper! {
    pub struct StandInMicrophone(ObjectSubclass<microphone::Microphone>)
        @extends gst::Bin, gst::Element, gst::Object;
}

fn microphone() -> DiscoveredDevice {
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
    gst::Element::register(
        None,
        "pipewiresrc",
        gst::Rank::NONE,
        StandInMicrophone::static_type(),
    )
    .unwrap();
    let a = bench(fixture.root());
    let mut engine = fixture.routed_engine(AudioBackend::Pipewire);
    fixture.set_transport(&mut engine, Arc::new(Connecting));
    discovery_lists(&engine, vec![a, microphone()]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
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

fn active_audio(engine: &Engine) -> Option<String> {
    let inner = engine.inner.lock();
    let audio = inner.session.as_ref()?.audio.as_ref()?;
    let active = audio.lock().active_id();
    Some(active)
}

/// Runs `back`, then waits until the program's sound comes from the microphone.
async fn heard_again(engine: &Engine, back: impl FnOnce()) {
    let switched = Arc::new(Notify::new());
    let switch = {
        let inner = engine.inner.lock();
        let audio = inner.session.as_ref().unwrap().audio.as_ref().unwrap();
        let switch = audio.lock().output().clone();
        switch
    };
    let handler = switch.connect_notify(Some("active-pad"), {
        let switched = Arc::clone(&switched);
        move |_, _| switched.notify_one()
    });
    back();
    let heard = tokio::time::timeout(Duration::from_secs(30), async {
        while active_audio(engine).as_deref() != Some(MIC) {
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
            assert_eq!(active_audio(&engine).as_deref(), Some("silence"), "{case}");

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
    let mix = serde_json::json!({"inputs": [{"input_id": MIC, "tracks": [1]}]});
    let engine = streaming(&fixture, None, mix).await;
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
    assert_eq!(active_audio(&engine).as_deref(), Some("silence"));
    heard_again(&engine, || discovery_lists(&engine, vec![microphone()])).await;
    engine.stop(None).await.expect("the stream stops");
}
