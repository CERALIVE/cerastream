//! A layout loses its main camera, and the format of that camera is set. The other one covers for it in
//! a format of its own, as it did in the box. The cameras of `camera_sequences.rs` all send MJPEG, so there
//! the format of one always suits the other. These two have none in common.

use super::*;
use crate::engine::config_change_tests::kept_link::Receiver;
use crate::engine::tests::camera_identity::unplug_during_change::{
    microphone, register_microphone, MIC,
};
use cerastream_ipc::messages::StartParams;

const FULL: (u32, u32) = (1920, 1080);
const FORMATS: [&str; 2] = ["video/x-h264", "image/jpeg"];
/// How often the engine looks after it, each time long after the last.
const ROUNDS: usize = 8;

/// A layout of `front`, which sends only H.264 at 30 fps through the UVC plugin, and `rear`, which
/// sends only MJPEG, at 60 as the inset. Either one is the main camera, with its format set and with
/// the microphone of the stream.
struct Pair {
    engine: Arc<Engine>,
    receiver: Receiver,
    main: usize,
    /// How far the engine's clock is ahead.
    ahead: Duration,
    _fixture: Fixture,
}

fn row(at: usize) -> DiscoveredDevice {
    if at == SECOND {
        return device("rear", "serial-B", &[FULL]);
    }
    let full = CapsEntry::new(FORMATS[MAIN])
        .dims(FULL.0, FULL.1)
        .framerate("30/1");
    family::dual_format(BOTH).with_caps_entries(vec![full])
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
        REAR_RATE.set([60, 30][main]).unwrap();
        drop(family::rig(&Fixture::new(), BOTH));
        camera_pictures::TAGS.set(()).unwrap();
        let alone = more.get("composition").is_some();
        let drawn = [(SECOND, FULL), (MAIN, FULL)];
        camera_pictures::watch(&drawn[..1 + usize::from(alone)]);
        SOFTWARE_COMPOSITOR.store(true, Ordering::SeqCst);
        register_microphone();
        let fixture = Fixture::new();
        let engine = Arc::new(fixture.routed_engine(AudioBackend::Pipewire));
        READY_TRIAL_SPEC.lock().push((
            Arc::as_ptr(&engine) as usize,
            ElementSpec::new("compositor"),
        ));
        let pair = Self {
            engine,
            receiver: Receiver::listen(),
            main,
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

    /// The main camera is unplugged with its microphone. Its source reports that twice, as the plugin and
    /// its base class do.
    fn unplug_the_main_camera(&self, left: DiscoveredDevice) {
        let id = CAMERAS[self.main].0;
        let source = self.source(id);
        GONE.lock().push(id.into());
        self.lists(vec![left]);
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

    async fn is_down(&self) {
        let down = || {
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            session
                .composition
                .as_ref()
                .is_some_and(|own| own.is_down())
        };
        let lost = async {
            while !down() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), lost)
            .await
            .expect("the layout notices the loss");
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

    /// The unplugged camera is back while the one `on_air` covers for it.
    async fn comes_back(&mut self, on_air: usize) {
        GONE.lock().clear();
        camera_pictures::expect(vec![(1, Look::one(on_air)), (2, self.both())]);
        self.lists(vec![row(MAIN), row(SECOND), microphone()]);
        assert_eq!(self.goes_on().await, 1, "one graph for the returned layout");
        camera_pictures::arrives(self.both()).await.unwrap();
        for (at, format) in FORMATS.iter().enumerate() {
            assert_eq!(self.sends(at).0, *format);
        }
    }
}

async fn covers(main: usize) {
    let mut pair = Pair::start(main).await;
    let stream = pair.stream();
    let set = pair.settings();
    let cover = 1 - main;
    camera_pictures::expect(vec![(1, Look::one(cover))]);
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

    camera_pictures::expect(vec![(1, Look::BLACK), (2, Look::one(SECOND))]);
    pair.lists(vec![row(SECOND)]);
    assert_eq!(pair.goes_on().await, 0, "the inset joins the black graph");
    assert_eq!(pair.graph(), black);
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.comes_back(SECOND).await;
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
        assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
        camera_pictures::arrives(Look::one(cover)).await.unwrap();
        switch(&pair.engine, CAMERAS[cover].0).await;
        pair.main = cover;

        pair.comes_back(cover).await;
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
    GONE.lock().push(id.into());
    pair.lists(vec![]);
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
