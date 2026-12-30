//! A smaller picture from the encoder that runs. No camera, microphone, mux or connection
//! takes part, so these tests count that work instead of timing it: a fake camera opens at
//! once, a real one takes most of the gap this avoids.

use super::*;
use crate::engine::authority::CutIn;
use crate::engine::change_policy::{ChangeDeadlines, REASON_GATE_TIMEOUT, REASON_NO_CAMERA};
use cerastream_ipc::error::ProcessErrorCode;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::StopParams;
use tokio::sync::oneshot;

const BOUND: Duration = Duration::from_secs(20);
const FULL: &str = "1920x1080";
const SMALL: &str = "1280x720";

mod shrinking {
    use super::*;

    /// The software encoder inside, found before the stand-in takes its name.
    pub static SOFTWARE: std::sync::OnceLock<gst::ElementFactory> = std::sync::OnceLock::new();

    #[derive(Default)]
    struct Size {
        width: u32,
        height: u32,
        changed: bool,
    }

    /// Takes the place of `x264enc`, with the `width` and `height` of the RK3588 encoder. Both
    /// can change while it plays and apply to the next picture. That one is a keyframe, after
    /// every picture of the old size.
    #[derive(Default)]
    pub struct Encoder {
        size: Arc<parking_lot::Mutex<Size>>,
        software: std::sync::OnceLock<gst::Element>,
    }

    impl Encoder {
        fn software(&self) -> &gst::Element {
            self.software.get().expect("constructed")
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Encoder {
        const NAME: &'static str = "CerastreamShrinkingEncoder";
        type Type = super::ShrinkingEncoder;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Encoder {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| {
                vec![
                    glib::ParamSpecUInt::builder("width")
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecUInt::builder("height")
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecUInt::builder("bitrate").build(),
                    glib::ParamSpecUInt::builder("key-int-max").build(),
                    glib::ParamSpecString::builder("speed-preset").build(),
                    glib::ParamSpecString::builder("tune").build(),
                ]
            })
        }

        fn set_property(&self, _: usize, value: &glib::Value, property: &glib::ParamSpec) {
            let mut size = self.size.lock();
            match property.name() {
                "width" => size.width = value.get().unwrap(),
                "height" => size.height = value.get().unwrap(),
                name @ ("bitrate" | "key-int-max") => {
                    return self.software().set_property_from_value(name, value);
                }
                name => {
                    let value: String = value.get().unwrap();
                    return self.software().set_property_from_str(name, &value);
                }
            }
            size.changed = true;
        }

        fn property(&self, _: usize, property: &glib::ParamSpec) -> glib::Value {
            match property.name() {
                "width" => self.size.lock().width.to_value(),
                "height" => self.size.lock().height.to_value(),
                name @ ("bitrate" | "key-int-max") => self.software().property_value(name),
                _ => property.default_value().clone(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            let scale = gst::ElementFactory::make("videoscale").build().unwrap();
            let filter = gst::ElementFactory::make("capsfilter").build().unwrap();
            let software = SOFTWARE.get().unwrap().create().build().unwrap();
            let bin = self.obj();
            let chain = [&scale, &filter, &software];
            bin.add_many(chain).unwrap();
            gst::Element::link_many(chain).unwrap();
            let input = scale.static_pad("sink").unwrap();
            for (name, target) in [
                ("sink", input.clone()),
                ("src", software.static_pad("src").unwrap()),
            ] {
                let template = bin.pad_template(name).unwrap();
                let pad = gst::GhostPad::from_template_with_target(&template, &target).unwrap();
                bin.add_pad(&pad).unwrap();
            }
            let size = Arc::clone(&self.size);
            input.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let mut size = size.lock();
                if std::mem::take(&mut size.changed) {
                    let mut caps = gst::Caps::builder("video/x-raw")
                        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1));
                    for (side, value) in [("width", size.width), ("height", size.height)] {
                        if value > 0 {
                            caps = caps.field(side, i32::try_from(value).unwrap());
                        }
                    }
                    filter.set_property("caps", caps.build());
                }
                gst::PadProbeReturn::Ok
            });
            self.software.set(software).unwrap();
        }
    }
    impl GstObjectImpl for Encoder {}
    impl ElementImpl for Encoder {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                [
                    ("sink", gst::PadDirection::Sink, "video/x-raw"),
                    ("src", gst::PadDirection::Src, "video/x-h264"),
                ]
                .map(|(name, direction, caps)| {
                    gst::PadTemplate::new(
                        name,
                        direction,
                        gst::PadPresence::Always,
                        &caps.parse::<gst::Caps>().unwrap(),
                    )
                    .unwrap()
                })
                .to_vec()
            })
        }
    }
    impl BinImpl for Encoder {}
}

glib::wrapper! {
    pub struct ShrinkingEncoder(ObjectSubclass<shrinking::Encoder>)
        @extends gst::Bin, gst::Element, gst::Object;
}

fn register_encoder() {
    shrinking::SOFTWARE.get_or_init(|| {
        let software = gst::ElementFactory::find("x264enc")
            .unwrap()
            .load()
            .unwrap();
        gst::Element::register(
            None,
            "x264enc",
            gst::Rank::NONE,
            ShrinkingEncoder::static_type(),
        )
        .unwrap();
        software
    });
}

/// The real connection, which a test can stop from taking bytes.
struct Gated {
    link: Arc<dyn Transport>,
    accepted: parking_lot::Mutex<Vec<u8>>,
    held: parking_lot::Mutex<bool>,
    released: parking_lot::Condvar,
}

impl Gated {
    fn hold(&self, held: bool) {
        *self.held.lock() = held;
        self.released.notify_all();
    }

    fn sizes(&self) -> Vec<(i32, i32)> {
        let accepted = self.accepted.lock().clone();
        sizes(accepted)
    }
}

impl Transport for Gated {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError> {
        self.link.start(cfg)
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        self.released
            .wait_while(&mut self.held.lock(), |held| *held);
        let sent = self.link.send(payload)?;
        self.accepted.lock().extend_from_slice(&payload[..sent]);
        Ok(sent)
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        self.link.stats()
    }
    fn set_input_rate_floor(&self, kbps: u32) {
        self.link.set_input_rate_floor(kbps);
    }
    fn stop(&self) {
        self.link.stop();
    }
}

/// Each picture size in `stream`, in order. A parser reads it from the stream's own headers,
/// not from what the engine or the encoder says.
fn sizes(stream: Vec<u8>) -> Vec<(i32, i32)> {
    let pipeline = gst::parse::launch(
        "appsrc name=in caps=video/mpegts,systemstream=(boolean)true,packetsize=(int)188 \
         ! tsdemux ! h264parse ! appsink name=out sync=false",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let element = |name: &str| pipeline.by_name(name).unwrap();
    let input = element("in").downcast::<gstreamer_app::AppSrc>().unwrap();
    let output = element("out").downcast::<gstreamer_app::AppSink>().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    input.push_buffer(gst::Buffer::from_slice(stream)).unwrap();
    input.end_of_stream().unwrap();
    let mut sizes: Vec<(i32, i32)> = Vec::new();
    while let Ok(sample) = output.pull_sample() {
        let caps = sample.caps().unwrap().structure(0).unwrap();
        let size = (caps.get("width").unwrap(), caps.get("height").unwrap());
        if sizes.last() != Some(&size) {
            sizes.push(size);
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    sizes
}

/// The size on `pad`, as the element before it negotiated it.
fn size_on(pad: &gst::Pad) -> (i32, i32) {
    let caps = pad.current_caps().unwrap();
    let picture = caps.structure(0).unwrap();
    (
        picture.get("width").unwrap(),
        picture.get("height").unwrap(),
    )
}

fn dims(size: &str) -> (i32, i32) {
    let (width, height) = size.split_once('x').unwrap();
    (width.parse().unwrap(), height.parse().unwrap())
}

struct Program {
    engine: Arc<Engine>,
    bus: EventBus,
    link: Arc<Gated>,
    receiver: Receiver,
}

/// Streams A and its microphone at `size` to a real SRT receiver.
async fn program(fixture: &Fixture, size: &str) -> Program {
    register_microphone();
    register_encoder();
    let receiver = Receiver::listen();
    let mut camera = bench(fixture.root());
    camera.caps_entries.push(
        CapsEntry::new("video/x-h264")
            .dims(852, 480)
            .framerate("30/1"),
    );
    camera.caps_summary = CapsSummary::from_entries(&camera.caps_entries);
    let mut params = uvc_start(&camera, "fixed", Some("off"));
    params.resolution = Some(size.into());
    params.audio = Some(serde_json::from_value(track()).unwrap());
    params.srt.port = receiver.port;
    let mut engine = fixture.routed_engine(AudioBackend::Pipewire);
    let link = Arc::new(Gated {
        link: engine.make_transport_unconnected().unwrap(),
        accepted: parking_lot::Mutex::default(),
        held: parking_lot::Mutex::default(),
        released: parking_lot::Condvar::new(),
    });
    fixture.set_transport(&mut engine, link.clone());
    let bus = EventBus::new();
    engine.set_bus(bus.clone());
    discovery_lists(&engine, vec![camera, microphone()]);
    engine.start(params).await.unwrap();
    // The kernel driver let go of the camera's node when the stream opened it.
    discovery_lists(&engine, vec![microphone()]);
    receiver.expect_tracks(&engine);
    engine.known_good_tick();
    Program {
        engine: Arc::new(engine),
        bus,
        link,
        receiver,
    }
}

/// What a replaced graph has to open or make again.
#[derive(Debug, PartialEq)]
struct Graph {
    /// The cameras that are open, by their open.
    cameras: Vec<(usize, &'static str, &'static str)>,
    camera_opens: usize,
    microphone_opens: usize,
    pipeline: gst::Pipeline,
    ring: usize,
    generation: u64,
}

impl Program {
    fn graph(&self) -> Graph {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("a live session");
        let (cameras, camera_opens) = {
            let bus = BUS.lock();
            let bus = bus.as_ref().unwrap();
            (bus.held.clone(), bus.opens.len())
        };
        Graph {
            cameras,
            camera_opens,
            microphone_opens: microphone::STATE.lock().1,
            pipeline: session.pipeline.clone(),
            ring: Arc::as_ptr(&session.egress.ring) as usize,
            generation: inner.counter,
        }
    }

    fn encoder(&self) -> gst::Element {
        let inner = self.engine.inner.lock();
        inner.session.as_ref().unwrap().encoder.clone().unwrap()
    }

    fn reported(&self) -> String {
        let inner = self.engine.inner.lock();
        inner.session.as_ref().unwrap().active_encode().resolution
    }

    fn change(
        &self,
        delta: serde_json::Value,
    ) -> tokio::task::JoinHandle<Result<ChangeConfigResult, EngineError>> {
        let engine = Arc::clone(&self.engine);
        let delta = serde_json::from_value(delta).unwrap();
        tokio::spawn(async move { engine.change_config(delta).await })
    }

    async fn resize(&self, size: &str) -> ChangeConfigResult {
        let change = self.change(serde_json::json!({ "resolution": size }));
        change.await.unwrap().expect("the Apply runs")
    }

    /// Reports once the mux has three pictures of `size`, wherever they go from there.
    fn encoded(&self, size: &str) -> oneshot::Receiver<()> {
        let (seen, report) = oneshot::channel();
        let seen = parking_lot::Mutex::new(Some(seen));
        let left = AtomicUsize::new(3);
        let size = dims(size);
        let pipeline = self.graph().pipeline;
        let input = pipeline.by_name("mux").unwrap();
        let input = input.static_pad("sink_65").expect("the program video");
        input.add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
            if size_on(pad) != size || left.fetch_sub(1, Ordering::SeqCst) > 1 {
                return gst::PadProbeReturn::Ok;
            }
            let _ = seen.lock().take().unwrap().send(());
            gst::PadProbeReturn::Remove
        });
        report
    }

    /// The sender takes nothing more, and the encoder has changed to `size`.
    async fn held_at(
        &self,
        size: &str,
    ) -> tokio::task::JoinHandle<Result<ChangeConfigResult, EngineError>> {
        // The hold must not outlast the change's own window.
        self.engine.set_change_deadlines(ChangeDeadlines {
            gate_ms: 15_000,
            ..ChangeDeadlines::PRODUCTION
        });
        let original = self.graph().pipeline;
        let mut encoded = self.encoded(size);
        self.link.hold(true);
        let mut change = self.change(serde_json::json!({ "resolution": size }));
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let deadline = tokio::time::sleep(BOUND);
        tokio::pin!(deadline);
        // Holding the original pipeline also keeps its pad probe alive after
        // retirement. Detect replacement directly instead of waiting for EOF.
        loop {
            tokio::select! {
                seen = &mut encoded => {
                    if seen.is_ok() {
                        return change;
                    }
                    self.link.hold(false);
                    panic!("lost the original mux before three pictures at {size}");
                }
                reply = &mut change => {
                    self.link.hold(false);
                    panic!("Apply ended before three held pictures at {size}: {reply:?}");
                }
                _ = tick.tick() => {
                    let same = self.engine.inner.lock().session.as_ref()
                        .is_some_and(|s| s.pipeline == original);
                    if !same {
                        self.link.hold(false);
                        panic!("Apply retired the original graph instead of resizing it to {size}");
                    }
                }
                _ = &mut deadline => {
                    self.link.hold(false);
                    panic!("the original graph stayed live without three pictures at {size}");
                }
            }
        }
    }

    /// A's cable comes out, and black takes its place.
    async fn unplug(&self) {
        let mut events = self.bus.subscribe();
        let source = BUS.lock().as_ref().unwrap().last_open.upgrade().unwrap();
        unplug_a();
        discovery_lists(&self.engine, vec![microphone()]);
        gst::element_error!(source, gst::ResourceError::Read, ("camera unplugged"));
        let lost = async {
            while !matches!(
                &events.recv().await.unwrap().params,
                Event::Error {
                    code: ProcessErrorCode::CaptureVideoError,
                    ..
                }
            ) {}
        };
        tokio::time::timeout(BOUND, lost).await.unwrap();
        assert_eq!(active_input(&self.engine).as_deref(), Some(STANDBY_LEG_ID));
        assert_eq!(waiting(&self.engine).0, [A]);
    }

    async fn stop(&self) {
        self.engine.stop(None).await.unwrap();
        self.receiver.expect_closed();
    }
}

// No heartbeat runs in this fixture. Inspect only events queued by the time Apply replies.
fn assert_change_events(
    mut events: tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::EventEnvelope>>,
    reply: &ChangeConfigResult,
    expected: Option<(&str, &str)>,
) {
    let mut terminal = false;
    while !events.is_empty() {
        let event = events.try_recv().unwrap();
        match &event.params {
            Event::ConfigChange {
                attempt_id,
                phase,
                reason,
                ..
            } if *phase != ConfigChangePhase::Applying => {
                assert!(!terminal, "duplicate terminal");
                assert_eq!(attempt_id, &reply.attempt_id);
                assert_eq!(*phase, reply.phase);
                assert_eq!(reason, &reply.reason);
                terminal = true;
                if let Some((size, input)) = expected {
                    let next = events
                        .try_recv()
                        .expect("missing status immediately after verdict");
                    let Event::Status {
                        state: StreamState::Streaming,
                        streaming: true,
                        attempt_id: None,
                        active_encode: Some(encode),
                        ..
                    } = &next.params
                    else {
                        panic!("expected full legacy program status, got {:?}", next.params);
                    };
                    assert_eq!(encode.resolution, size);
                    assert_eq!(encode.pipeline_playing, Some(true));
                    assert_eq!(encode.active_input.as_deref(), Some(input));
                }
            }
            Event::Status {
                state: StreamState::Streaming,
                ..
            } if terminal => {
                panic!(
                    "unexpected streaming status after verdict: {:?}",
                    event.params
                );
            }
            _ => {}
        }
    }
    assert!(terminal, "missing terminal for {reply:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_size_change_opens_nothing_and_keeps_the_graph() {
    let name = "a_size_change_opens_nothing_and_keeps_the_graph";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let mut sent = vec![dims(FULL)];
    for size in [SMALL, FULL].repeat(5) {
        let events = program.bus.subscribe();
        let reply = program.resize(size).await;
        assert_change_events(events, &reply, Some((size, A)));
        sent.push(dims(size));
        assert_eq!(reply.phase, ConfigChangePhase::Applied, "{reply:?}");
        assert_eq!(program.link.sizes(), sent, "applied, but not yet sent");
        assert_eq!(program.graph(), before, "{size}");
        assert_eq!(program.reported(), size);
        assert_eq!(active_input(&program.engine).as_deref(), Some(A));
        assert_eq!(active_audio(&program.engine), MIC);
        let saved = program.engine.known_good_confirmed().unwrap();
        assert_eq!(saved.resolution.as_deref(), Some(size));
    }
    program.receiver.expect_tracks(&program.engine);
    program.stop().await;
    program.receiver.check_timeline();
    // Two pictures at 30 fps are 6000 ticks of the 90 kHz clock.
    let longest = program.receiver.longest_picture();
    assert!(longest <= 6_010, "{longest} ticks without a picture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn applied_waits_until_the_connection_took_the_new_size() {
    let name = "applied_waits_until_the_connection_took_the_new_size";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let change = program.held_at(SMALL).await;
    assert!(!change.is_finished(), "applied while the sender was stuck");
    assert_eq!(program.reported(), FULL);
    assert_eq!(program.link.sizes(), [dims(FULL)]);
    program.link.hold(false);
    let reply = change.await.unwrap().unwrap();
    assert_eq!(reply.phase, ConfigChangePhase::Applied, "{reply:?}");
    assert_eq!(program.link.sizes(), [dims(FULL), dims(SMALL)]);
    assert_eq!(program.graph(), before);
    program.stop().await;
}

/// The graph that handles a lost camera is the one that was running all along.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unplug_during_the_change_is_an_ordinary_camera_loss() {
    let name = "an_unplug_during_the_change_is_an_ordinary_camera_loss";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let events = program.bus.subscribe();
    let change = program.held_at(SMALL).await;
    program.unplug().await;
    program.link.hold(false);
    let reply = change.await.unwrap().unwrap();
    assert_change_events(events, &reply, Some((SMALL, STANDBY_LEG_ID)));
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Applied, StreamState::Streaming),
        "black has the new size too: {reply:?}"
    );
    assert_eq!(program.graph().pipeline, before.pipeline);
    assert_eq!(program.graph().camera_opens, before.camera_opens);
    assert_eq!(program.reported(), SMALL);
    assert_eq!(active_audio(&program.engine), MIC);
    program.receiver.expect_tracks(&program.engine);

    plug_back_in(&program.engine);
    assert_eq!(active_input(&program.engine).as_deref(), Some(A));
    assert_eq!(program.graph().pipeline, before.pipeline);
    program.receiver.expect_tracks(&program.engine);
    assert_eq!(program.link.sizes(), [dims(FULL), dims(SMALL)]);
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_camera_lost_before_the_change_keeps_the_old_size() {
    let name = "a_camera_lost_before_the_change_keeps_the_old_size";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let (entered, applying) = oneshot::channel();
    let (resume, held) = oneshot::channel();
    *program.engine.applying_barrier.lock() = Some((entered, held));
    let events = program.bus.subscribe();
    let change = program.change(serde_json::json!({ "resolution": SMALL }));
    tokio::time::timeout(BOUND, applying)
        .await
        .unwrap()
        .unwrap();
    program.unplug().await;
    resume.send(()).unwrap();
    let reply = change.await.unwrap().unwrap();
    assert_change_events(events, &reply, Some((FULL, STANDBY_LEG_ID)));
    assert_eq!(reply.phase, ConfigChangePhase::Reverted, "{reply:?}");
    assert_eq!(reply.reason.as_deref(), Some(REASON_NO_CAMERA));
    assert_eq!(program.graph().pipeline, before.pipeline);
    assert_eq!(program.reported(), FULL);
    program.receiver.expect_tracks(&program.engine);
    assert_eq!(program.link.sizes(), [dims(FULL)]);
    program.stop().await;
}

/// Without its keyframe no viewer can show the new size, whatever the encoder reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_size_without_its_keyframe_is_undone_in_the_same_graph() {
    let name = "a_size_without_its_keyframe_is_undone_in_the_same_graph";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let output = program.encoder().static_pad("src").unwrap();
    output.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
        let flags = info.buffer().unwrap().flags();
        if size_on(pad) == dims(SMALL) && !flags.contains(gst::BufferFlags::DELTA_UNIT) {
            gst::PadProbeReturn::Drop
        } else {
            gst::PadProbeReturn::Ok
        }
    });
    let events = program.bus.subscribe();
    let reply = program.resize(SMALL).await;
    assert_change_events(events, &reply, Some((FULL, A)));
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{reply:?}"
    );
    assert_eq!(reply.reason.as_deref(), Some(REASON_GATE_TIMEOUT));
    assert_eq!(program.graph(), before);
    assert_eq!(program.reported(), FULL);
    let saved = program.engine.known_good_confirmed().unwrap();
    assert_eq!(saved.resolution.as_deref(), Some(FULL));
    program.receiver.expect_tracks(&program.engine);
    assert_eq!(program.link.sizes().last(), Some(&dims(FULL)));
    program.stop().await;
}

/// The restart and its rollback are still there for an encoder that fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_encoder_that_fails_on_the_new_size_is_replaced() {
    let name = "an_encoder_that_fails_on_the_new_size_is_replaced";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let events = program.bus.subscribe();
    let change = program.held_at(SMALL).await;
    assert_eq!(program.graph(), before);
    gst::element_error!(
        program.encoder(),
        gst::StreamError::Encode,
        ("the job failed")
    );
    program.link.hold(false);
    let reply = change.await.unwrap().unwrap();
    assert_change_events(events, &reply, Some((FULL, A)));
    assert_eq!(
        (reply.phase, reply.state),
        (ConfigChangePhase::Reverted, StreamState::Streaming),
        "{reply:?}"
    );
    assert_ne!(program.graph().pipeline, before.pipeline);
    assert_eq!(program.reported(), FULL);
    assert_eq!(active_input(&program.engine).as_deref(), Some(A));
    program.receiver.expect_tracks(&program.engine);
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_wins_over_a_size_still_on_its_way() {
    let name = "stop_wins_over_a_size_still_on_its_way";
    if !in_own_process(module_path!(), name) {
        return;
    }
    let fixture = Fixture::new();
    let program = program(&fixture, FULL).await;
    let before = program.graph();
    let events = program.bus.subscribe();
    let change = program.held_at(SMALL).await;
    assert_eq!(program.graph(), before);
    let stream = program.engine.inner.lock().current_stream().unwrap().0;
    let engine = Arc::clone(&program.engine);
    engine.clone().serving();
    let stop = tokio::spawn(async move {
        let params = StopParams {
            attempt_id: Some(stream),
            cause: Some(StopCause::Operator),
            ..StopParams::default()
        };
        engine.stop(Some(params)).await
    });
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let ended = tokio::time::timeout(BOUND, async {
        while !stop.is_finished() {
            tick.tick().await;
            if program.engine.inner.lock().stop_cuts_in(CutIn::Apply) {
                program.link.hold(false);
            }
            program.engine.session_retirement_tick();
        }
    });
    ended.await.expect("Stop ends the stream");
    let stopped = stop.await.unwrap().unwrap();
    program.engine.close_runner().await;
    assert_eq!(stopped.state, StreamState::Idle);
    assert_eq!(
        stopped.outcome,
        Some(cerastream_ipc::messages::TargetedStopOutcome::Released)
    );
    let reply = change.await.unwrap().unwrap();
    assert_change_events(events, &reply, None);
    assert_eq!(reply.reason.as_deref(), Some("stopped"), "{reply:?}");
    program.receiver.expect_closed();
}

/// Only a size inside the picture the inputs have, and nothing else, stays in the graph.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_other_change_still_replaces_the_graph() {
    if !in_own_process(
        module_path!(),
        "every_other_change_still_replaces_the_graph",
    ) {
        return;
    }
    for (what, start, delta) in [
        (
            "a rate as well",
            FULL,
            serde_json::json!({"resolution": SMALL, "framerate": 25.0}),
        ),
        (
            "the camera picked again",
            FULL,
            serde_json::json!({"resolution": SMALL, "input_id": A}),
        ),
        (
            "a size beyond the inputs",
            "852x480",
            serde_json::json!({"resolution": FULL}),
        ),
        (
            "the size it has",
            FULL,
            serde_json::json!({"resolution": FULL}),
        ),
    ] {
        let fixture = Fixture::new();
        let program = program(&fixture, start).await;
        let before = program.graph();
        let size = delta["resolution"].as_str().unwrap().to_owned();
        let events = program.bus.subscribe();
        let reply = program.change(delta).await.unwrap().unwrap();
        assert_change_events(events, &reply, Some((&size, A)));
        assert_eq!(reply.phase, ConfigChangePhase::Applied, "{what}: {reply:?}");
        let after = program.graph();
        assert_ne!(after.pipeline, before.pipeline, "{what}");
        assert!(after.camera_opens > before.camera_opens, "{what}");
        assert_eq!(program.reported(), size, "{what}");
        program.stop().await;
    }
}
