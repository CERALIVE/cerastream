//! A layout loses its main camera, and the format of that camera is set. The other one covers for it in
//! a format of its own, as it did in the box. The cameras of `camera_sequences.rs` all send MJPEG, so there
//! the format of one always suits the other. These two have none in common, or differ in their rate.

use super::*;
use crate::engine::capture::resolve::{sysfs_root, SYSFS_ROOT};
use crate::engine::composition::DRAWS_ALONE;
use crate::engine::config_change_tests::kept_link::Receiver;
use crate::engine::tests::camera_identity::unplug_during_change::{
    microphone, register_microphone, MIC,
};
use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_ipc::messages::StartParams;

#[path = "layout_cover/in_graph.rs"]
mod in_graph;

const FULL: (u32, u32) = (1920, 1080);
const FORMATS: [&str; 2] = ["video/x-h264", "image/jpeg"];
/// `front` offers MJPEG too, as a Pocket 3 does.
static DUAL: OnceLock<()> = OnceLock::new();
/// How often the engine looks after it, each time long after the last.
const ROUNDS: usize = 8;
/// The USB port of each camera.
const PORTS: [&str; 3] = ["5-1", "6-1", "7-1"];

/// A third camera like `rear` is there too.
static SPARE: OnceLock<()> = OnceLock::new();
/// How long the engine waits for a close, for a test that decides itself when the close ends.
static CLOSE_WAIT: OnceLock<Duration> = OnceLock::new();

fn port(at: usize) -> std::path::PathBuf {
    sysfs_root().join("sys/bus/usb/devices").join(PORTS[at])
}

/// The camera is plugged in. Its unit has another number each time.
fn plug(at: usize) {
    static NUMBER: AtomicUsize = AtomicUsize::new(4);
    let _ = std::fs::remove_dir_all(port(at));
    std::fs::create_dir_all(port(at)).unwrap();
    let number = NUMBER.fetch_add(1, Ordering::SeqCst).to_string();
    let unit = [
        ("busnum", &PORTS[at][..1]),
        ("devnum", number.as_str()),
        ("idVendor", "2ca3"),
        ("idProduct", "0023"),
    ];
    for (name, value) in unit {
        std::fs::write(port(at).join(name), value).unwrap();
    }
}

/// Every camera is plugged in again.
fn plug_in_all() {
    GONE.lock().clear();
    for at in [MAIN, SECOND, THIRD] {
        if !port(at).exists() {
            plug(at);
        }
    }
}

/// How often the camera was opened since the last [`Pair::unplug`] or return.
fn opened(at: usize) -> usize {
    let opened = OPENED.lock();
    opened.iter().filter(|id| *id == CAMERAS[at].0).count()
}

/// The most black pictures that a refused change sends, one second of them. It sent 4 on this path of the
/// engine when that was measured. A slow computer needs longer to close the graph that failed.
const BRIEF: usize = 30;

/// A change that takes a new graph.
fn edit() -> Value {
    json!({"codec": "h264", "bitrate": {"min_bitrate": 600, "max_bitrate": 6000}})
}

/// A layout of `front`, which sends only H.264 at 30 fps through the UVC plugin, and `rear`, which
/// sends only MJPEG, at 60 as the inset. Either one is the main camera, with its format set and with
/// the microphone of the stream.
struct Pair {
    engine: Arc<Engine>,
    receiver: Receiver,
    main: usize,
    /// Its compositor draws the inset alone, so the inset covers in the graph that is on air.
    in_graph: bool,
    /// How far the engine's clock is ahead.
    ahead: Duration,
    _fixture: Fixture,
}

fn row(at: usize) -> DiscoveredDevice {
    let mut row = match at {
        MAIN => front_with(&FORMATS[..1 + usize::from(DUAL.get().is_some())]),
        _ => device(CAMERAS[at].0, CAMERAS[at].1, &[FULL]),
    };
    row.usb_attachment = UsbAttachment::at_port(&sysfs_root(), &format!("usb:{}", PORTS[at]));
    row
}

fn front_with(formats: &[&str]) -> DiscoveredDevice {
    let modes = formats.iter().map(|format| {
        let full = CapsEntry::new(format).dims(FULL.0, FULL.1);
        full.framerate("30/1")
    });
    family::dual_format(BOTH).with_caps_entries(modes.collect())
}

/// The camera as it is while its driver offers no format that the engine can open.
fn without_a_format(at: usize) -> DiscoveredDevice {
    let raw = CapsEntry::new("video/x-raw")
        .dims(640, 480)
        .framerate("30/1");
    row(at).with_caps_entries(vec![raw])
}

impl Pair {
    async fn start(main: usize) -> Self {
        Self::start_with(main, json!({})).await
    }

    async fn start_with(main: usize, more: Value) -> Self {
        OWN.set(&[FULL]).unwrap();
        REAR.set(FULL).unwrap();
        // A main camera has to send the rate that is set. An inset has its own.
        let fast = main == MAIN || more.get("framerate").is_some();
        REAR_RATE.set(if fast { 60 } else { 30 }).unwrap();
        drop(family::rig(&Fixture::new(), BOTH));
        camera_pictures::TAGS.set(()).unwrap();
        let alone = more.get("composition").is_some();
        let mut drawn = vec![(SECOND, FULL)];
        drawn.extend((alone || DUAL.get().is_some()).then_some((MAIN, FULL)));
        drawn.extend(SPARE.get().map(|()| (THIRD, FULL)));
        camera_pictures::watch(&drawn);
        SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
        register_microphone();
        let fixture = Fixture::new();
        *SYSFS_ROOT.lock() = Some(fixture.root().to_path_buf());
        plug_in_all();
        let mut engine = fixture.routed_engine(AudioBackend::Pipewire);
        if let Some(wait) = CLOSE_WAIT.get() {
            let kept = Arc::get_mut(&mut engine.kept_capture);
            kept.expect("nothing is open yet").close_wait = Some(*wait);
        }
        let engine = Arc::new(engine);
        engine.set_bus(cerastream_ipc::EventBus::new());
        READY_TRIAL_SPEC.lock().push((
            Arc::as_ptr(&engine) as usize,
            ElementSpec::new("compositor"),
        ));
        let pair = Self {
            engine,
            receiver: Receiver::listen(),
            main,
            in_graph: DRAWS_ALONE.load(Ordering::SeqCst),
            ahead: Duration::ZERO,
            _fixture: fixture,
        };
        let mut rows = vec![row(main), microphone()];
        rows.extend((!alone).then(|| row(1 - main)));
        pair.lists(rows);
        let format = [("libuvch264", "uvc_h264"), ("usb_mjpeg", "mjpeg")][main];
        let mut choice = json!({
            "pipeline": format.0, "input_mode": format.1, "input_id": CAMERAS[main].0,
            "picture_shape": "widescreen",
            "composition": {"secondary_input_id": CAMERAS[1 - main].0, "layout": "pip-top-right"},
            "audio": {"mode": "device", "device": MIC, "codec": "opus"},
            "srt": {"host": "127.0.0.1", "port": pair.receiver.port, "latency_ms": 200},
        });
        let look = if alone { Look::one(main) } else { pair.both() };
        camera_pictures::expect(vec![(1, look)]);
        let more = more.as_object().unwrap().clone();
        choice.as_object_mut().unwrap().extend(more);
        launch_as(&pair.engine, choice).await;
        camera_pictures::arrives(look).await.unwrap();
        pair
    }

    fn both(&self) -> Look {
        Look {
            main: Some(self.main),
            inset: Some(1 - self.main),
        }
    }

    fn lists(&self, rows: Vec<DiscoveredDevice>) {
        *self.engine.device_registry_guard() = registry_with_devices(rows);
    }

    fn graph(&self) -> gst::Pipeline {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("the stream goes on");
        session.pipeline.clone()
    }

    fn stream(&self) -> impl PartialEq + std::fmt::Debug {
        self.engine.inner.lock().current_stream()
    }

    fn source(&self, id: &str) -> gst::Element {
        let inner = self.engine.inner.lock();
        let mut legs = inner.session.as_ref().unwrap().legs.iter();
        legs.find(|leg| leg.id == id).unwrap().elements[0].clone()
    }

    fn settings(&self) -> StartParams {
        self.engine.inner.lock().intent.intended.clone().unwrap()
    }

    /// The main camera is unplugged with its microphone.
    fn unplug_the_main_camera(&self, left: DiscoveredDevice) {
        self.unplug(self.main, vec![left]);
    }

    /// A camera is unplugged, and discovery lists what is `left`. Its source reports that twice, as the
    /// plugin and its base class do.
    fn unplug(&self, at: usize, left: Vec<DiscoveredDevice>) {
        let id = CAMERAS[at].0;
        let source = self.source(id);
        GONE.lock().push(id.into());
        std::fs::remove_dir_all(port(at)).unwrap();
        OPENED.lock().clear();
        self.lists(left);
        gst::element_error!(
            source,
            gst::ResourceError::Read,
            ("UVC device disconnected")
        );
        gst::element_error!(
            source,
            gst::StreamError::Failed,
            ("Internal data stream error.")
        );
    }

    /// A change is refused while `rear` covers, and that camera is on air again. The graph that failed has no
    /// camera, so it sends black for a moment.
    async fn refuses_a_change(&self) {
        let set = self.settings();
        camera_pictures::allow_black(BRIEF);
        *matrix::FAIL_NEXT.lock() = Some(CAMERAS[SECOND].0.into());
        let phase = change(&self.engine, edit()).await;
        assert_eq!(phase, ConfigChangePhase::Reverted);
        camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
        let black = BRIEF - camera_pictures::allow_black(0);
        println!("Black pictures: {black}, {BRIEF} at most");
        assert_eq!(self.settings(), set);
    }

    /// The camera is unplugged. Only discovery tells that, with what is `left`.
    fn leaves_the_list(&self, at: usize, left: Vec<DiscoveredDevice>) {
        GONE.lock().push(CAMERAS[at].0.into());
        std::fs::remove_dir_all(port(at)).unwrap();
        self.lists(left);
    }

    /// The camera sends pictures now. On a slow computer that can take a moment.
    async fn plays(&self, at: usize) {
        let plays = || {
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session.sends_since(CAMERAS[at].0).is_some()
        };
        let playing = async {
            while !plays() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), playing)
            .await
            .expect("the camera sends pictures");
    }

    /// The new graphs that a lost main camera takes, and the same again for its return.
    fn graphs(&self) -> usize {
        usize::from(!self.in_graph)
    }

    /// The layout has noticed that its main camera is gone.
    async fn is_down(&self) {
        let lost = async {
            while self.has(self.main) {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), lost)
            .await
            .expect("the layout notices the loss");
    }

    /// The camera is open in the graph that is on air.
    fn has(&self, at: usize) -> bool {
        let inner = self.engine.inner.lock();
        let mut legs = inner.session.as_ref().unwrap().legs.iter();
        legs.any(|leg| leg.id == CAMERAS[at].0)
    }

    /// The engine looks after the stream [`ROUNDS`] times, as its supervision loop does. How many new
    /// graphs that took.
    async fn goes_on(&mut self) -> usize {
        let mut graphs = 0;
        for _ in 0..ROUNDS {
            self.ahead += Duration::from_secs(40);
            let now = Instant::now() + self.ahead;
            {
                let mut inner = self.engine.inner.lock();
                let ctx = inner.session.as_mut().and_then(|own| own.rebind.as_mut());
                if let Some(ctx) = ctx {
                    ctx.test_clock = Some(Arc::new(move || now));
                }
            }
            self.engine.settled_rebind_tick();
            // A camera that is back shows that it sends before viewers see it.
            for at in [MAIN, SECOND] {
                let silent = SILENT.lock().iter().any(|id| *id == CAMERAS[at].0);
                if self.in_graph && self.has(at) && !silent {
                    self.plays(at).await;
                }
            }
            let later = now + Duration::from_secs(35);
            composition_suspend_tick_at(&mut self.engine.inner.lock(), later);
            let before = self.graph();
            self.engine
                .internal_transition_tick(&tokio::runtime::Handle::current());
            let rests = || {
                self.engine.known_good_tick();
                let inner = self.engine.inner.lock();
                !inner.change_in_flight && !inner.transition_scheduled
            };
            let over = async {
                while !rests() {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(Duration::from_secs(20), over)
                .await
                .expect("the rebuild ends");
            graphs += usize::from(self.graph() != before);
        }
        graphs
    }

    fn sends(&self, at: usize) -> (String, i32, i32, gst::Fraction) {
        matrix::pad(&self.engine, CAMERAS[at].0).expect("the camera is open")
    }

    /// The unplugged main camera is back while the one `on_air` covers for it.
    async fn comes_back(&mut self, on_air: usize) {
        self.is_complete_again(on_air, self.graphs()).await;
    }

    async fn is_complete_again(&mut self, on_air: usize, graphs: usize) {
        plug_in_all();
        OPENED.lock().clear();
        camera_pictures::expect(vec![(1, Look::one(on_air)), (2, self.both())]);
        self.lists(vec![row(MAIN), row(SECOND), microphone()]);
        let (took, now) = (self.goes_on().await, self.remembers());
        assert_eq!(took, graphs, "graphs for the return: {now}");
        camera_pictures::arrives(self.both()).await.unwrap();
        for (at, format) in FORMATS.iter().enumerate() {
            assert_eq!(self.sends(at).0, *format);
        }
    }

    /// The main camera is away for a moment, and back before the other one covers for it. A layout sends
    /// nothing without it, and opens its inset anew too, so for a moment there is no box.
    async fn blinks(&mut self) {
        camera_pictures::none_was_wrong().unwrap();
        let cover = Look::one(1 - self.main);
        if self.in_graph {
            camera_pictures::expect(vec![(1, cover)]);
        }
        self.unplug(self.main, vec![row(1 - self.main), microphone()]);
        self.is_down().await;
        if self.in_graph {
            camera_pictures::arrives(cover).await.unwrap();
            camera_pictures::expect(vec![(1, cover), (2, self.both())]);
        }
        plug_in_all();
        self.lists(vec![row(MAIN), row(SECOND), microphone()]);
        assert_eq!(self.goes_on().await, 0, "the same graph goes on");
        if !self.in_graph {
            camera_pictures::expect_anew(vec![(1, Look::one(self.main)), (2, self.both())]);
        }
        camera_pictures::arrives(self.both()).await.unwrap();
    }

    /// What the engine keeps once both cameras are back, apart from times.
    fn remembers(&self) -> String {
        let inner = self.engine.inner.lock();
        let (intent, rebuild) = (&inner.intent, &inner.rebuild);
        let session = inner.session.as_ref().unwrap();
        let ctx = session.rebind.as_ref().unwrap();
        let cameras = format!("{:?}", session.cameras);
        let cameras: Vec<_> = cameras
            .split(", ")
            // A camera that was plugged in again has another USB unit.
            .filter(|own| {
                !["next_key", "number", "inode"]
                    .iter()
                    .any(|key| own.starts_with(key))
            })
            .collect();
        let opened: Vec<_> = ctx.committed_at.keys().collect();
        format!(
            "{cameras:?} {opened:?} {:?} {:?} {:?} {} {:?} {} {} {:?} {:?}",
            ctx.lanes,
            ctx.capture_causes,
            intent.suspension,
            intent.resume_attempts,
            intent.refusal,
            intent.waiting_for_inset,
            intent.projection_diverged,
            rebuild.layout_primary,
            rebuild.mode_owner,
        )
    }

    /// One camera is unplugged for a while, and nobody presses anything. The other one is on air alone, and
    /// then both are back in their places. Only a lost main camera takes new graphs, one for each way.
    async fn drops_out(&mut self, at: usize) {
        let other = 1 - at;
        let graphs = usize::from(at == self.main) * self.graphs();
        camera_pictures::expect(vec![(1, Look::one(other))]);
        let mut left = vec![row(other)];
        left.extend((at == SECOND).then(microphone));
        self.plays(other).await;
        self.unplug(at, left);
        if at == self.main {
            self.is_down().await;
        }
        assert_eq!(self.goes_on().await, graphs, "graphs for the loss");
        camera_pictures::arrives(Look::one(other)).await.unwrap();
        self.is_complete_again(other, graphs).await;
    }
}

async fn covers(main: usize) {
    let mut pair = Pair::start(main).await;
    let stream = pair.stream();
    let set = pair.settings();
    let cover = 1 - main;
    camera_pictures::expect(vec![(1, Look::one(cover))]);
    pair.plays(cover).await;
    pair.unplug_the_main_camera(row(cover));
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
    camera_pictures::arrives(Look::one(cover)).await.unwrap();
    let rate = i32::try_from(rate_of(CAMERAS[cover].0)).unwrap();
    let own = (
        FORMATS[cover].into(),
        1920,
        1080,
        gst::Fraction::new(rate, 1),
    );
    assert_eq!(pair.sends(cover), own);
    check_program(&pair.engine, "1920x1080", 30);
    assert_eq!(pair.settings(), set, "what is set stays for the return");
    pair.receiver.expect_program(&pair.engine);

    pair.comes_back(cover).await;
    assert_eq!(pair.settings(), set);
    check_program(&pair.engine, "1920x1080", 30);
    assert_eq!(pair.stream(), stream);
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mjpeg_inset_covers_for_a_main_camera_set_to_h264() {
    if isolated() {
        covers(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_h264_inset_covers_for_a_main_camera_set_to_mjpeg() {
    if isolated() {
        covers(SECOND).await;
    }
}

/// The inset cannot be opened at all when the main camera drops. The stream is black, and stays on that one
/// graph until something changes: then the inset covers after all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cover_that_cannot_open_leaves_one_black_graph_that_both_cameras_can_join() {
    if !isolated() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let stream = pair.stream();
    camera_pictures::expect(vec![(1, Look::BLACK)]);
    pair.unplug_the_main_camera(without_a_format(SECOND));
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, 1, "one black graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();
    let black = pair.graph();
    let refusal = |pair: &Pair| pair.engine.inner.lock().intent.refusal.clone();
    assert!(refusal(&pair).is_some_and(|why| why.contains("rear")));

    camera_pictures::expect(vec![(1, Look::BLACK), (2, Look::one(SECOND))]);
    pair.lists(vec![row(SECOND)]);
    assert_eq!(pair.goes_on().await, 0, "the inset joins the black graph");
    assert_eq!(pair.graph(), black);
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.comes_back(SECOND).await;
    assert_eq!(refusal(&pair), None, "the next one is logged again");
    assert_eq!(pair.stream(), stream);
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

/// The inset sends nothing from that open on, counted from now. A cover opens it to check it, and then in
/// its graph.
fn falls_silent_at(open: usize) {
    let rear = || CAMERAS[SECOND].0.to_owned();
    let silent = Box::new(move || SILENT.lock().push(rear()));
    AT_OPEN.lock().push((rear(), open, silent));
}

/// The cover sends nothing. The stream is black, and stays on that one graph until the inset sends pictures
/// again. Then the pair comes back with each camera in its place.
async fn is_black_until_the_inset_sends(mut pair: Pair, open: usize) {
    let (stream, set) = (pair.stream(), pair.settings());
    assert_eq!(pair.goes_on().await, 1, "one black graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();
    let black = pair.graph();
    assert_eq!(pair.goes_on().await, 0, "it stays");
    // The cover, and then at most one try of the camera each time the engine looks after it.
    assert!((2..=open + 2 * ROUNDS).contains(&opened(SECOND)));

    camera_pictures::expect(vec![(1, Look::BLACK), (2, Look::one(SECOND))]);
    SILENT.lock().clear();
    assert_eq!(pair.goes_on().await, 0, "the inset joins the black graph");
    assert_eq!(pair.graph(), black);
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.is_complete_again(SECOND, 1).await;
    assert_eq!((pair.stream(), pair.settings()), (stream, set));
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

async fn has_a_silent_cover(open: usize) {
    let pair = Pair::start(MAIN).await;
    camera_pictures::expect(vec![(1, Look::BLACK)]);
    falls_silent_at(open);
    pair.plays(SECOND).await;
    pair.unplug_the_main_camera(row(SECOND));
    pair.is_down().await;
    is_black_until_the_inset_sends(pair, open).await;
}

/// The check of the cover sees no picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cover_that_sends_nothing_leaves_one_black_graph_that_both_cameras_can_join() {
    if isolated() {
        has_a_silent_cover(1).await;
    }
}

/// The check sees pictures, and then the graph of the cover gets none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cover_that_falls_silent_after_its_check_still_waits_for_the_pair() {
    if isolated() {
        has_a_silent_cover(2).await;
    }
}

/// A hub takes both cameras away at once. The stream is black on one graph, and both come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_cameras_of_a_layout_drop_at_once_and_return() {
    if !isolated() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let stream = pair.stream();
    // The compositor of this test goes on with the main camera until the graph is replaced.
    let alone = Look::one(MAIN);
    camera_pictures::expect(vec![(1, pair.both()), (2, alone), (3, Look::BLACK)]);
    pair.unplug_the_main_camera(row(SECOND));
    pair.unplug(SECOND, vec![]);
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, 1, "one black graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();
    assert_eq!(pair.goes_on().await, 0, "it stays");

    let one = [MAIN, SECOND].map(|at| (2, Look::one(at)));
    let mut now = vec![(1, Look::BLACK), (3, pair.both())];
    now.extend(one);
    camera_pictures::expect(now);
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    assert_eq!(pair.goes_on().await, 1, "one graph for the pair");
    camera_pictures::arrives(pair.both()).await.unwrap();
    assert_eq!(pair.stream(), stream);
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

/// The main camera is unplugged, the other one covers for it, and the operator switches to that one. Both
/// come back in their new order, each in its own format, and the same way back again.
async fn swaps(main: usize) {
    let mut pair = Pair::start(main).await;
    let stream = pair.stream();
    let set = pair.settings();
    for _ in 0..2 {
        let cover = 1 - pair.main;
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        pair.unplug_the_main_camera(row(cover));
        pair.is_down().await;
        assert_eq!(pair.goes_on().await, pair.graphs(), "for the cover");
        camera_pictures::arrives(Look::one(cover)).await.unwrap();
        switch(&pair.engine, CAMERAS[cover].0).await;
        pair.main = cover;

        // Each camera has another place now.
        pair.is_complete_again(cover, 1).await;
        let rate = i32::try_from(rate_of("rear")).unwrap();
        assert_eq!(pair.sends(SECOND).3, gst::Fraction::new(rate, 1));
        check_program(&pair.engine, "1920x1080", 30);
        // The output and the mode of the main camera are reported apart.
        let encode = {
            let inner = pair.engine.inner.lock();
            inner.session.as_ref().unwrap().active_encode()
        };
        assert_eq!(
            (encode.resolution.as_str(), encode.framerate),
            ("1920x1080", 30.0)
        );
        let mode = encode.capture.unwrap().active_source.unwrap();
        assert_eq!(mode.input_id, CAMERAS[cover].0);
        assert_eq!((mode.width, mode.height), (1920, 1080));
        let own = if cover == SECOND { rate } else { 30 };
        assert_eq!(mode.framerate, f64::from(own));
        assert_eq!(pair.goes_on().await, 0, "the pair stays");
    }
    assert_eq!(pair.settings(), set, "both are in their old places");
    assert_eq!(pair.stream(), stream);
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_returns_after_a_switch_to_its_mjpeg_inset_and_back() {
    if isolated() {
        swaps(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_returns_after_a_switch_to_its_h264_inset_and_back() {
    if isolated() {
        swaps(SECOND).await;
    }
}

/// A Pocket 3 and an FX30, which sends only 60 fps, drop out in turn, again and again. The one that leads is
/// `main`, or the other one if the operator `switches` to it at the first loss. That is the only thing he does.
async fn drop_out_in_turn(main: usize, switches: bool, fps: i32) {
    DUAL.set(()).unwrap();
    let mut rate = json!({});
    if fps == 60 {
        rate = json!({"framerate": 60});
    }
    let mut pair = Pair::start_with(main, rate).await;
    let stream = pair.stream();
    if switches {
        let cover = 1 - main;
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        pair.unplug_the_main_camera(row(cover));
        pair.is_down().await;
        assert_eq!(pair.goes_on().await, pair.graphs(), "for the cover");
        camera_pictures::arrives(Look::one(cover)).await.unwrap();
        switch(&pair.engine, CAMERAS[cover].0).await;
        pair.main = cover;
        pair.is_complete_again(cover, 1).await;
    }
    let set = pair.settings();
    let mut known = None;
    for round in 0..3 {
        println!("round {round}: {} blinks", CAMERAS[pair.main].0);
        pair.blinks().await;
        for at in [pair.main, 1 - pair.main] {
            println!("round {round}: {} drops out", CAMERAS[at].0);
            pair.drops_out(at).await;
            assert_eq!(pair.sends(MAIN).3, gst::Fraction::new(30, 1));
            assert_eq!(pair.sends(SECOND).3, gst::Fraction::new(60, 1));
            check_program(&pair.engine, "1920x1080", fps);
            assert_eq!(pair.settings(), set);
        }
        let now = pair.remembers();
        assert_eq!(known.get_or_insert(now.clone()), &now, "round {round}");
    }
    assert_eq!(pair.stream(), stream);
    pair.receiver.expect_program(&pair.engine);
    pair.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_returns_every_time_after_one_switch_to_a_60_fps_camera() {
    if isolated() {
        drop_out_in_turn(MAIN, true, 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_returns_every_time_with_a_60_fps_inset() {
    if isolated() {
        drop_out_in_turn(MAIN, false, 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_returns_every_time_with_a_60_fps_main_camera() {
    if isolated() {
        drop_out_in_turn(SECOND, false, 60).await;
    }
}

/// The camera that leads since a Switch is away, and a setting is changed meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_does_not_cancel_the_return_of_a_camera_that_leads_by_switch() {
    if !isolated() {
        return;
    }
    DUAL.set(()).unwrap();
    let mut pair = Pair::start_with(MAIN, json!({"audio": {"mode": "none"}})).await;
    for edit in [None, Some(json!({"codec": "h264"}))] {
        let cover = 1 - pair.main;
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        pair.unplug_the_main_camera(row(cover));
        pair.is_down().await;
        assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
        camera_pictures::arrives(Look::one(cover)).await.unwrap();
        if let Some(edit) = edit {
            assert_eq!(change(&pair.engine, edit).await, ConfigChangePhase::Applied);
            camera_pictures::arrives(Look::one(cover)).await.unwrap();
            assert_eq!(pair.goes_on().await, 0, "the change is the cover");
        } else {
            switch(&pair.engine, CAMERAS[cover].0).await;
            pair.main = cover;
        }
        pair.comes_back(cover).await;
        check_program(&pair.engine, "1920x1080", 30);
    }
    pair.engine.stop(None).await.unwrap();
}

/// A camera that sends only 60 fps gets the number of the lost main camera, which sent the 30 that are set.
/// It leads the pair in its place, now and after it dropped out itself.
async fn is_led_by_a_60_fps_newcomer() {
    DUAL.set(()).unwrap();
    NEXT_REAR_RATE.set(60).unwrap();
    let mut pair = Pair::start(SECOND).await;
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    pair.unplug_the_main_camera(row(MAIN));
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, pair.graphs(), "for the cover");
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    REPLACED.store(true, Ordering::SeqCst);
    for returns in [false, true] {
        if returns {
            camera_pictures::expect(vec![(1, Look::one(MAIN))]);
            pair.unplug_the_main_camera(row(MAIN));
            pair.is_down().await;
            assert_eq!(pair.goes_on().await, pair.graphs(), "for the cover");
            camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
        }
        plug_in_all();
        camera_pictures::expect(vec![(1, Look::one(MAIN)), (2, pair.both())]);
        let new = device("rear", "serial-N", &[FULL]);
        pair.lists(vec![row(MAIN), new, microphone()]);
        assert_eq!(pair.goes_on().await, pair.graphs(), "for the pair");
        camera_pictures::arrives(pair.both()).await.unwrap();
        assert_eq!(pair.sends(SECOND).3, gst::Fraction::new(60, 1));
        check_program(&pair.engine, "1920x1080", 30);
    }
    pair.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_60_fps_camera_on_the_number_of_the_lost_main_one_leads_the_pair() {
    if isolated() {
        is_led_by_a_60_fps_newcomer().await;
    }
}

/// A 30 fps camera covers in a 60 fps stream. Each of its pictures is sent twice, and none is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slower_cover_sends_a_picture_at_every_step_of_the_stream() {
    if !isolated() {
        return;
    }
    let mut pair = Pair::start_with(SECOND, json!({"framerate": 60})).await;
    camera_pictures::expect(vec![(1, Look::one(MAIN))]);
    pair.unplug(SECOND, vec![row(MAIN), microphone()]);
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    pair.receiver.expect_program(&pair.engine);
    let mark = pair.receiver.mark();
    pair.receiver.expect_pictures(mark, 40);
    pair.receiver.expect_even_steps(mark, [1500, 1800]);
    pair.engine.stop(None).await.unwrap();
}

/// A change is refused while the inset covers in a graph of its own. The black is as brief as in
/// [`in_graph`], where the same limit holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_change_under_the_cover_is_black_only_for_a_moment() {
    if !isolated() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    camera_pictures::expect(vec![(1, Look::one(SECOND))]);
    pair.unplug_the_main_camera(row(SECOND));
    pair.is_down().await;
    assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.refuses_a_change().await;
    pair.comes_back(SECOND).await;
    pair.engine.stop(None).await.unwrap();
}

/// The settings change in the two seconds before the cover starts, and again while it is on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_can_change_around_the_cover_for_an_h264_main_camera() {
    if !isolated() {
        return;
    }
    let mut pair = Pair::start_with(MAIN, json!({"audio": {"mode": "none"}})).await;
    let format = pair.settings().input_mode;
    camera_pictures::expect(vec![(1, Look::one(SECOND))]);
    pair.unplug_the_main_camera(row(SECOND));
    pair.is_down().await;
    let moved = json!({"secondary_input_id": "rear", "layout": "pip-bottom-left"});
    let edits = [
        json!({"codec": "h264"}),
        json!({"composition": moved}),
        // CeraUI repeats the pipeline that is set with other settings.
        json!({"pipeline": "libuvch264", "codec": "h264"}),
    ];
    for edit in edits {
        assert_eq!(change(&pair.engine, edit).await, ConfigChangePhase::Applied);
        camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
        assert_eq!(pair.sends(SECOND).0, FORMATS[SECOND]);
        assert_eq!(pair.goes_on().await, 0, "the change is the cover");
    }
    assert_eq!(pair.settings().input_mode, format);
    pair.comes_back(SECOND).await;
    pair.engine.stop(None).await.unwrap();
}

/// The only camera is unplugged, and another one that has no format in common with it gets its number.
async fn is_followed_by_a_new_camera(main: usize) {
    let alone = json!({"audio": {"mode": "none"}, "composition": null});
    let mut pair = Pair::start_with(main, alone).await;
    let id = CAMERAS[main].0;
    camera_pictures::expect(vec![(1, Look::BLACK)]);
    let source = pair.source(id);
    pair.leaves_the_list(main, vec![]);
    gst::element_error!(
        source,
        gst::ResourceError::Read,
        ("UVC device disconnected")
    );
    assert_eq!(pair.goes_on().await, 0, "black without a new graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();

    // The stand-in for H.264 cameras draws the mark of `front` under any number.
    GONE.lock().clear();
    camera_pictures::expect(vec![(1, Look::BLACK), (2, Look::one(MAIN))]);
    let new = match main {
        MAIN => device(id, "serial-N", &[FULL]),
        _ => DiscoveredDevice {
            id: id.into(),
            serial: Some("serial-N".into()),
            ..row(MAIN)
        },
    };
    pair.lists(vec![new]);
    assert_eq!(pair.goes_on().await, 0);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    assert_eq!(active(&pair.engine), id);
    assert_eq!(pair.sends(main).0, FORMATS[1 - main]);
    pair.engine.stop(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_mjpeg_camera_on_the_number_of_a_lost_h264_one_is_on_air() {
    if isolated() {
        is_followed_by_a_new_camera(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_h264_camera_on_the_number_of_a_lost_mjpeg_one_is_on_air() {
    if isolated() {
        is_followed_by_a_new_camera(SECOND).await;
    }
}

/// The format that is set is for one camera, under any number. Every other one opens in its own best.
#[test]
fn a_format_belongs_to_the_camera_it_was_chosen_for() {
    use crate::engine::capture::resolve::{format_owner, resolve_input_kind_in_mode};
    use crate::engine::capture::CaptureIntent;
    use crate::engine::devices::CaptureFamily;
    use crate::engine::session::resolve_overrides;
    use cerastream_core::graph::{SourceKind, VideoCodec};
    use cerastream_core::sources::InputKind;

    let camera = |id: &str, serial: &str, formats: &[&str]| {
        let modes = formats.iter().map(|format| {
            let mode = CapsEntry::new(format).dims(1920, 1080);
            mode.framerate("30/1")
        });
        DiscoveredDevice {
            serial: Some(serial.into()),
            ..device(id, serial, &[FULL]).with_caps_entries(modes.collect())
        }
    };
    let own = camera("front", "own", &FORMATS);
    let mut params: StartParams = serde_json::from_value(json!({
        "pipeline": "usb_mjpeg", "input_mode": "mjpeg", "input_id": "front",
        "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000},
    }))
    .unwrap();
    params.format_owner = format_owner(&params, std::slice::from_ref(&own));
    assert!(params.format_owner.is_some());
    let overrides = resolve_overrides(&params).unwrap();
    let opens = |camera: &DiscoveredDevice| {
        let intent = CaptureIntent::Explicit(SourceKind::UsbMjpeg);
        let mode = Some(CaptureFamily::Mjpeg);
        resolve_input_kind_in_mode(intent, camera, &overrides, VideoCodec::H264, mode)
    };
    for same in [&own, &camera("front-2", "own", &FORMATS)] {
        assert!(
            matches!(opens(same), Ok(InputKind::Mjpeg { .. })),
            "{same:?}"
        );
    }
    for other in [&FORMATS[..], &FORMATS[..1]] {
        let other = camera("front", "other", other);
        assert!(
            matches!(opens(&other), Ok(InputKind::UvcH264 { .. })),
            "{other:?}"
        );
    }
    // Its own format is never replaced in silence.
    assert!(opens(&camera("front", "own", &FORMATS[..1])).is_err());

    // The owner stays in the engine. Settings that name none mean what they always did.
    let sent = serde_json::to_value(&params).unwrap();
    assert!(!sent.as_object().unwrap().contains_key("format_owner"));
    let older: StartParams = serde_json::from_value(sent).unwrap();
    let overrides = resolve_overrides(&older).unwrap();
    let opens = |camera: &DiscoveredDevice| {
        let intent = CaptureIntent::Explicit(SourceKind::UsbMjpeg);
        let mode = Some(CaptureFamily::Mjpeg);
        resolve_input_kind_in_mode(intent, camera, &overrides, VideoCodec::H264, mode)
    };
    assert!(matches!(opens(&own), Ok(InputKind::Mjpeg { .. })));
    assert!(opens(&camera("front", "other", &FORMATS[..1])).is_err());
}
